import { createHash } from 'node:crypto'
import { globSync, lstatSync, mkdirSync, readFileSync, readdirSync, realpathSync, writeFileSync } from 'node:fs'
import { rm } from 'node:fs/promises'
import { dirname, join, relative } from 'node:path'
import { isDeepStrictEqual } from 'node:util'

const hash = bytes => createHash('sha256').update(bytes).digest('hex')
const skills = ['skills/agyrs-code-intel/SKILL.md', 'skills/agyrs-edit-shell/SKILL.md']
const agyFiles = ['plugin.json', 'hooks.json', 'rules/AGENTS.md', ...skills, 'assets/logo.svg', 'LICENSE']
const digestFiles = (dir, files) => Object.fromEntries(files.map(file => [file, hash(readFileSync(join(dir, file)))]))

export function pluginInputs(root, profile, exe, surface) {
  const agy = join(root, 'antigravity/agyrs')
  const mcp = JSON.parse(readFileSync(join(agy, 'mcp_config.json'), 'utf8')).mcpServers.agyrs
  const eager = Object.keys(mcp.tools).filter(name => mcp.tools[name].eager)
  const binary = hash(readFileSync(exe))
  if (surface.agy.candidate.eager.length !== 4 ||
      !isDeepStrictEqual(eager.sort(), [...surface.agy.candidate.eager].sort()) ||
      hash(readFileSync(join(agy, 'bin/agyrs.exe'))) !== binary) {
    throw new Error('Inconsistent staged tools, skills, hooks or binary')
  }
  return {
    agy: { dir: agy, target: join(profile, '.gemini/config/plugins/agyrs'), files: digestFiles(agy, agyFiles),
      config: hash(readFileSync(join(agy, 'mcp_config.json'))) },
  }
}

// Correlate saved hook receipts with this trial's engine. Never read discovery credentials.
export function pluginActivity(state, cwd, evidence) {
  const pid = evidence.find(e => e.kind === 'ipc')?.pid
  const sameRoot = path => typeof path === 'string' && !relative(cwd, path)
  const receipts = pattern => globSync('plugin-data/' + pattern, { cwd: state })
    .map(file => JSON.parse(readFileSync(join(state, file), 'utf8')))
  const bound = receipts('hook-state/announce-*.json').some(record => record.ws_roots?.some(sameRoot) &&
    record.servers?.some(server => pid && server.pid === pid && server.bound === true))
  const hookEdits = receipts('checkpoints/*/*/t[0-9]*.json').filter(record =>
    record.source === 'hook' && sameRoot(record.root)).length
  return { bound, hookEdits }
}

// Only the dedicated, otherwise empty Antigravity benchmark profile is writable.
// Keep the packaged hook commands (including the absolute, staged binary path).
export async function withAgyPlugin(profile, { dir, target, files }, server, run) {
  if (target !== join(profile, '.gemini/config/plugins/agyrs') ||
      relative(dirname(target), realpathSync.native(dirname(target))) || readdirSync(dirname(target)).length) {
    throw new Error('Expected an empty local benchmark plugin directory')
  }
  mkdirSync(target)
  const created = lstatSync(target, { bigint: true })
  try {
    for (const file of agyFiles) {
      const content = readFileSync(join(dir, file))
      if (hash(content) !== files[file]) throw new Error('Antigravity plugin changed: ' + file)
      mkdirSync(dirname(join(target, file)), { recursive: true })
      writeFileSync(join(target, file), content, { flag: 'wx' })
    }
    const config = JSON.stringify({ mcpServers: { agyrs: server } })
    writeFileSync(join(target, 'mcp_config.json'), config, { flag: 'wx' })
    const result = await run()
    if (readFileSync(join(target, 'mcp_config.json'), 'utf8') !== config || !isDeepStrictEqual(files, digestFiles(target, agyFiles))) {
      throw new Error('Antigravity plugin changed during trial')
    }
    return result
  } finally {
    const current = lstatSync(target, { bigint: true })
    if (!current.isDirectory() || current.ino !== created.ino || current.dev !== created.dev ||
        relative(target, realpathSync.native(target))) throw new Error('Plugin directory replaced')
    await rm(target, { recursive: true, maxRetries: 6, retryDelay: 250 })
  }
}
