// Opt-in check of the installed Antigravity host against a real agyrs checkout.
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { homedir } from 'node:os'
import { dirname, isAbsolute, join, relative, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { isDeepStrictEqual, parseArgs } from 'node:util'

const server = 'agyrs_agyrs'
const script = fileURLToPath(import.meta.url)
const pluginDir = join(homedir(), '.gemini', 'config', 'plugins', 'agyrs')
const sliceDefinition = join(homedir(), '.gemini', 'antigravity-cli', 'mcp', server, 'read_slices.json')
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
export function verifyHostEvents(events, workspace, expected) {
  const last = events.at(-1)
  if (last?.event !== 'result' || last.result?.status !== 'SUCCESS' || last.result?.denied_actions?.length) {
    throw new Error('Host result missing, unsuccessful, or contains denied_actions')
  }
  const completed = new Set()
  for (const { step_update: step } of events) {
    if (step?.step_type !== 'tool') continue
    const info = step.tool_info ?? {}
    if (step.state === 'ERROR' || info.error) throw new Error(`Host tool failed: ${step.tool_name}`)
    if (step.state !== 'DONE') continue
    const params = info.parameters ?? {}
    let name = step.tool_name
    let args = params
    if (name === 'read_file' && typeof params.Path === 'string' && isAbsolute(params.Path) &&
        relative(sliceDefinition, params.Path) === '') {
      continue // Loading this one lazy definition is part of the read_slices flow.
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
    if (info.output !== expected[name].output) throw new Error(`Host output differs from the direct CLI for ${name}`)
    completed.add(name)
  }
  for (const name of Object.keys(expected)) {
    if (!completed.has(name)) throw new Error(`Missing completed host call: ${name}`)
  }
}

function main(argv) {
  const { values, positionals } = parseArgs({
    args: argv, allowPositionals: true,
    options: { help: { type: 'boolean' }, oracle: { type: 'string' } },
  })
  if (values.help) {
    console.log('Usage: node scripts/verify-antigravity.mjs [agyrs-workspace] [--oracle output-oracle.json]')
    return
  }
  if (positionals.length > 1) throw new Error('Expected one agyrs source workspace')
  const workspace = resolve(positionals[0] ?? join(dirname(script), '..'))
  const config = JSON.parse(readFileSync(join(pluginDir, 'mcp_config.json'), 'utf8')).mcpServers.agyrs
  const golden = values.oracle ? JSON.parse(readFileSync(values.oracle, 'utf8')) : null
  const requests = {
    batch_search: { inputs: { queries: [search] }, cli: 'search', key: 'search' },
    read_slices: { inputs: { slices }, cli: 'read', key: 'read_merged' },
  }
  for (const req of Object.values(requests)) {
    const input = JSON.stringify({ cwd: workspace, ...req.inputs })
    const stdout = run(config.command, [req.cli, '--json-stdin', '--no-ipc'], {
      cwd: workspace, env: { ...process.env, ...config.env }, input,
    })
    // The CLI appends one final newline when printing the MCP text result.
    req.output = stdout.replace(/\r?\n$/, '')
    if (golden && createHash('sha256').update(req.output).digest('hex') !== golden[req.key]) {
      throw new Error(`Direct ${req.cli} output differs from frozen oracle ${req.key}`)
    }
  }
  if (!/^  \d+: /m.test(requests.batch_search.output) ||
      slices.some(s => !requests.read_slices.output.includes('== ' + s.path + ' [rev:'))) {
    throw new Error('The chosen workspace must contain the real agyrs search and symbol fixtures')
  }
  const calls = Object.entries(requests)
    .map(([name, req]) => server + '/' + name + ' ' + JSON.stringify({ cwd: workspace, ...req.inputs }))
  const prompt = 'Perform these two local read-only MCP calls exactly once with the supplied arguments. ' +
    'Load the lazy read_slices definition if needed. Report the match count and both revs after completion.\n' +
    calls.join('\n')
  const settings = { permissions: { allow: Object.keys(requests).map(name => 'mcp(' + server + '/' + name + ')') } }
  const start = performance.now()
  const stdout = run('agy', [
    '--print', prompt, '--settings', JSON.stringify(settings), '--output-format', 'stream-json', '--print-timeout', '100s',
  ], { cwd: workspace })
  verifyHostEvents(stdout.split(/\r?\n/).filter(Boolean).map(line => JSON.parse(line)), workspace, requests)
  console.log('Verified batch_search and read_slices through agy (' + Math.round(performance.now() - start) + ' ms)')
}

if (process.argv[1] && resolve(process.argv[1]) === script) {
  try {
    main(process.argv.slice(2))
  } catch (error) {
    console.error(error.message)
    process.exitCode = 1
  }
}
