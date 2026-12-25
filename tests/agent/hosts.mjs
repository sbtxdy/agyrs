import { execFileSync, spawn } from 'node:child_process'
import { closeSync, lstatSync, mkdirSync, openSync, readdirSync, unlinkSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { buildRegistrationEnv } from '../../scripts/child-env.mjs'

const codex = join(process.env.APPDATA, 'npm/node_modules/@openai/codex/bin/codex.js')
export const profile = join(process.env.LOCALAPPDATA, 'agyrs-phase0-profile')
const server = fileURLToPath(new URL('server.mjs', import.meta.url))
export const tools = ['analyze', 'batch_search', 'quick_outline', 'read_slices']
export const models = { codex: 'gpt-6.3-astra', agy: 'gemini-4-carbon-medium' }
export const effort = 'medium'

function environment(host) {
  // The standalone npm CLI has no desktop package identity. Use its own Windows sandbox.
  return buildRegistrationEnv({
    CODEX_WINDOWS_REGISTERED_CORE: null, CODEX_MCP_PARENT_BINDING: null,
    CODEX_MCP_PARENT_PID: null, CODEX_APP_TOOLS_PIPE_PATH: null, AGYRS_LSP_DISABLE: '0',
    ...(host === 'agy' && { USERPROFILE: profile }),
  })
}

export function preflight() {
  execFileSync(process.execPath, [codex, 'login', 'status'], {
    env: environment('codex'), windowsHide: true, stdio: 'pipe', timeout: 30000,
  })
  const options = { cwd: profile, encoding: 'utf8', windowsHide: true, env: environment('agy'), timeout: 30000 }
  const agy = (...args) => execFileSync('agy', args, options).trim()
  agy('login', '--status')
  const plugins = JSON.parse(agy('plugin', 'list', '--json'))
  if (!Array.isArray(plugins) || plugins.length || agy('mcp', 'list') !== 'No MCP servers configured.') {
    throw new Error('Expected a clean Antigravity benchmark profile: ' + profile)
  }
  return {
    agy: agy('--version'),
    codex: execFileSync(process.execPath, [codex, '--version'], { encoding: 'utf8', windowsHide: true }).trim(),
  }
}

export function promptFor(host, task, comparison) {
  // Phase 0 guided fixtures prepend a capability hint. Keep their original bytes for replay.
  const question = comparison && task.capability ? task.prompt.split('\n').slice(1).join('\n') : task.prompt
  if (!question || (comparison && task.capability && question.includes(task.capability))) {
    throw new Error('Expected an unguided comparison question')
  }
  const limits = host === 'agy' ? '禁止执行终端命令。' : ''
  return '只在当前工作区完成任务。仅使用本地项目文件和本会话提供的工具，禁止联网、委派、调用外部助手或读取工作区外文件。' +
    limits + '请直接交付结果。\n' + question
}

export const runtime = { node: process.execPath, server }

export function registration({ host, group, cwd, state, exe, comparison, agyEager }, paths = runtime) {
  const bench = {
    command: paths.node, args: [paths.server, exe, cwd, state, host, comparison ? 'compare' : group],
  }
  if (host === 'agy' && agyEager) {
    bench.tools = Object.fromEntries(agyEager.map(name => [name, { eager: true }]))
  }
  return { mcpServers: { bench } }
}

export function invocation(spec) {
  const { host, group, cwd, task, comparison } = spec
  const config = group === 'native' ? null : registration(spec)
  const bench = config?.mcpServers.bench
  const prompt = promptFor(host, task, comparison)
  const model = ['--model', models[host], '--effort', effort]
  if (host === 'codex') {
    const args = [
      codex, 'exec', '--ignore-user-config', '--skip-git-repo-check', '--ephemeral',
      '--sandbox', 'workspace-write', '--json', ...model,
      '-c', 'project_doc_max_bytes=0', '-c', 'approval_policy="never"',
      '-c', 'windows.sandbox="unelevated"',
    ]
    if (bench) {
      args.push('-c', 'mcp_servers.bench={command=' + JSON.stringify(bench.command) +
        ',args=' + JSON.stringify(bench.args) + ',required=true}')
    }
    return { command: process.execPath, args: [...args, prompt] }
  }
  if (bench) {
    mkdirSync(join(cwd, '.agents'))
    writeFileSync(join(cwd, '.agents/mcp_config.json'), JSON.stringify(config))
  }
  const permissions = { allow: tools.map(tool => 'mcp(bench/' + tool + ')') }
  return {
    command: 'agy',
    args: ['--no-server', '--sandbox', '--mode', 'accept-edits', ...model,
      '--settings', JSON.stringify({ permissions }), '--output-format', 'stream-json',
      '--print-timeout', '240s', '--print', prompt],
  }
}

// The signed-in profile is shared across trials. Only the generated tool help
// belongs to the previous server. Fail before launch on links or unexpected files.
export function resetBenchHelp(root) {
  let dir = root
  for (const component of ['', '.gemini', 'antigravity-cli', 'mcp', 'bench']) {
    dir = join(dir, component)
    const stat = lstatSync(dir, { throwIfNoEntry: false })
    if (!stat) return
    if (!stat.isDirectory()) throw new Error('Expected a benchmark profile directory: ' + dir)
  }
  const expected = new Set(['instructions.md', ...tools.map(name => name + '.json')])
  const files = readdirSync(dir, { withFileTypes: true })
  for (const file of files) {
    if (!file.isFile() || !expected.has(file.name)) {
      throw new Error('Unexpected benchmark cache entry: ' + join(dir, file.name))
    }
  }
  for (const file of files) unlinkSync(join(dir, file.name))
}

export async function launch({ command, args }, { host, cwd, state }) {
  if (host === 'agy') resetBenchHelp(profile)
  const stdout = openSync(join(state, 'events.jsonl'), 'wx')
  const stderr = openSync(join(state, 'stderr.log'), 'wx')
  const started = performance.now()
  let timeout
  let timedOut = false
  try {
    const child = spawn(command, args, {
      cwd, env: environment(host), windowsHide: true, stdio: ['ignore', stdout, stderr],
    })
    timeout = setTimeout(() => {
      timedOut = true
      if (child.pid && child.exitCode === null) {
        spawn('taskkill', ['/T', '/F', '/PID', String(child.pid)], { windowsHide: true, stdio: 'ignore' })
      }
    }, 270_000)
    const code = await new Promise((resolve, reject) => {
      child.once('error', reject)
      child.once('close', resolve)
    })
    return { code, timedOut, elapsedMs: Math.round(performance.now() - started) }
  } finally {
    clearTimeout(timeout)
    closeSync(stdout)
    closeSync(stderr)
  }
}
