import { execFileSync, spawn } from 'node:child_process'
import { closeSync, lstatSync, mkdirSync, openSync, readdirSync, unlinkSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { buildRegistrationEnv } from '../../scripts/child-env.mjs'
import { withAgyPlugin } from './plugins.mjs'

export const profile = join(process.env.LOCALAPPDATA, 'agyrs-phase0-profile')
const server = fileURLToPath(new URL('server.mjs', import.meta.url))
export const tools = ['analyze', 'batch_search', 'quick_outline', 'read_slices']
export const models = { agy: 'gemini-4-carbon-medium' }
export const effort = 'medium'

function environment() {
  // Do not pass the desktop host's process bindings into the isolated CLI.
  return buildRegistrationEnv({
    CODEX_WINDOWS_REGISTERED_CORE: null, CODEX_MCP_PARENT_BINDING: null,
    CODEX_MCP_PARENT_PID: null, CODEX_APP_TOOLS_PIPE_PATH: null,
    AGYRS_LSP_DISABLE: '0', USERPROFILE: profile,
  })
}

export function preflight(agyBin = 'agy') {
  const options = { cwd: profile, encoding: 'utf8', windowsHide: true, env: environment(), timeout: 30000 }
  const agy = (...args) => execFileSync(agyBin, args, options).trim()
  agy('login', '--status')
  const plugins = JSON.parse(agy('plugin', 'list', '--json'))
  if (!Array.isArray(plugins) || plugins.length || agy('mcp', 'list') !== 'No MCP servers configured.') {
    throw new Error('Expected a clean Antigravity benchmark profile: ' + profile)
  }
  return { agy: agy('--version') }
}

export function promptFor(host, task, comparison, surface = false, plugins = false) {
  // Phase 0 guided fixtures prepend a capability hint. Keep their original bytes for replay.
  const question = comparison && task.capability ? task.prompt.split('\n').slice(1).join('\n') : task.prompt
  if (!question || (comparison && task.capability && question.includes(task.capability))) {
    throw new Error('Expected an unguided comparison question')
  }
  const limits = task.repo ? '工作区为固定版本的源码快照。禁止运行项目代码、安装依赖或生成构建产物。' : host === 'agy' && !surface ? '禁止执行终端命令。' : ''
  const outside = plugins ? '除当前工具的本地帮助、规则和技能说明外，禁止读取工作区外文件。' : ''
  return '只在当前工作区完成任务。仅使用本地项目文件和本会话提供的工具，禁止联网、委派、调用外部助手' +
    (outside ? '。' + outside : '或读取工作区外文件。') +
    limits + '请直接交付结果。\n' + question
}

export const runtime = { node: process.execPath, server }

export function registration({ host, group, cwd, state, exe, comparison, agyEager, surface }, paths = runtime) {
  const bench = {
    command: paths.node, args: [paths.server, exe, cwd, state, host, surface ? 'surface-' + group : comparison ? 'compare' : group],
  }
  if (host === 'agy' && agyEager) {
    bench.tools = Object.fromEntries(agyEager.map(name => [name, { eager: true }]))
  }
  return { mcpServers: { bench } }
}

export function invocation(spec) {
  const { host, group, cwd, task, comparison, plugins } = spec
  if (host !== 'agy') throw new Error('Only Antigravity supports new benchmark runs')
  const config = group === 'native' ? null : registration(spec)
  const bench = config?.mcpServers.bench
  const prompt = promptFor(host, task, comparison, spec.surface, plugins)
  const model = ['--model', models[host], '--effort', effort]
  if (bench && !plugins) {
    mkdirSync(join(cwd, '.agents'))
    writeFileSync(join(cwd, '.agents/mcp_config.json'), JSON.stringify(config))
  }
  const service = plugins ? 'agyrs_agyrs' : 'bench'
  const permissions = { allow: (spec.surface?.names ?? tools).map(tool => 'mcp(' + service + '/' + tool + ')') }
  return {
    command: 'agy', pluginServer: plugins && bench,
    args: ['--no-server', '--sandbox', '--mode', spec.surface ? 'auto' : 'accept-edits', ...model,
      '--settings', JSON.stringify({ permissions }), '--output-format', 'stream-json',
      '--print-timeout', task.repo ? '540s' : '240s', '--print', prompt],
  }
}

// The signed-in profile is shared across trials. Only the generated tool help
// belongs to the previous server. Fail before launch on links or unexpected files.
export function resetBenchHelp(root, names = tools, plugin = false) {
  let dir = root
  for (const component of ['', '.gemini', 'antigravity-cli', 'mcp', plugin ? 'agyrs_agyrs' : 'bench']) {
    dir = join(dir, component)
    const stat = lstatSync(dir, { throwIfNoEntry: false })
    if (!stat) return
    if (!stat.isDirectory()) throw new Error('Expected a benchmark profile directory: ' + dir)
  }
  const expected = new Set(['instructions.md', ...names.map(name => name + '.json')])
  const files = readdirSync(dir, { withFileTypes: true })
  for (const file of files) {
    if (!file.isFile() || !expected.has(file.name)) {
      throw new Error('Unexpected benchmark cache entry: ' + join(dir, file.name))
    }
  }
  for (const file of files) unlinkSync(join(dir, file.name))
}

export async function launch(request, spec) {
  if (spec.host !== 'agy') throw new Error('Unsupported benchmark host')
  resetBenchHelp(profile, spec.cacheTools, Boolean(spec.plugins))
  if (request.pluginServer) return withAgyPlugin(profile, spec.plugins.agy, request.pluginServer, () => execute(request, spec))
  return execute(request, spec)
}

async function execute({ command, args }, { cwd, state, task, plugins }) {
  const stdout = openSync(join(state, 'events.jsonl'), 'wx')
  const stderr = openSync(join(state, 'stderr.log'), 'wx')
  const started = performance.now()
  let timeout
  let timedOut = false
  try {
    const env = environment()
    if (plugins) Object.assign(env, { AGYRS_IPC_DIR: join(state, 'ipc'), AGYRS_PLUGIN_DATA: join(state, 'plugin-data'), AGYRS_SESSION_IPC: '1' })
    const child = spawn(command, args, {
      cwd, env, windowsHide: true, stdio: ['ignore', stdout, stderr],
    })
    timeout = setTimeout(() => {
      timedOut = true
      if (child.pid && child.exitCode === null) {
        spawn('taskkill', ['/T', '/F', '/PID', String(child.pid)], { windowsHide: true, stdio: 'ignore' })
      }
    }, task?.repo ? 570_000 : 270_000)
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
