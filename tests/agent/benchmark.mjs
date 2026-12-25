import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import {
  lstatSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync,
} from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { parseArgs } from 'node:util'
import { tasks } from './fixtures.mjs'
import { effort, invocation, launch, models, preflight, profile, runtime, tools } from './hosts.mjs'
import { loadToolManifest } from '../../scripts/hygiene/manifest.mjs'
import { comparisonTasks } from './report.mjs'
import { report } from './trace.mjs'

const here = dirname(fileURLToPath(import.meta.url))
const root = resolve(here, '../..')
const hash = data => createHash('sha256').update(data).digest('hex')
const save = (file, data) => writeFileSync(file, JSON.stringify(data, null, 2) + '\n', { flag: 'wx' })

// A separate experiment for low uptake. Both arms receive the same concrete example.
const examples = {
  task_context: 'analyze {"action":"task_context","symbol":"canReserve"}',
  pack_context: 'analyze {"action":"pack_context","paths":["src/order.ts"],"from_deps":2}',
  semantic_refs: 'analyze {"action":"semantic_refs","path":"src/rate.ts","line":1,"character":16}',
  dedup: 'read_slices {"slices":[{"path":"policy.py","start_line":2,"end_line":13}],"dedup":true}（仅第二次）',
}

function plan(rounds, seed, { example, inventory, compare, task }) {
  const ids = compare ? comparisonTasks(task) : null
  const selected = tasks.filter(t => ids ? ids.includes(t.id) :
    (!example || t.capability === example) && (!inventory || t.id === inventory))
  const pairs = selected.flatMap(({ id, capability }) =>
    ['full', compare ? 'baseline' : capability ? 'no-' + capability : 'native'].map(group => ({ task: id, group })))
  const order = []
  for (let round = 1; round <= rounds; round++) {
    // Reverse each shuffled block on the next round to balance order within host.
    if (round % 2) {
      for (let i = pairs.length - 1; i > 0; i--) {
        seed = (Math.imul(1664525, seed) + 1013904223) >>> 0
        const index = Math.floor((seed / 2 ** 32) * (i + 1))
        const swap = pairs[index]
        pairs[index] = pairs[i]
        pairs[i] = swap
      }
    } else {
      pairs.reverse()
    }
    for (const pair of pairs) order.push({ round, ...pair })
  }
  return order
}

function snapshot(cwd) {
  const files = Object.create(null)
  function visit(dir) {
    for (const name of readdirSync(join(cwd, dir))) {
      const key = dir ? dir + '/' + name : name
      const path = join(cwd, key)
      const stat = lstatSync(path)
      if (stat.isDirectory()) visit(key)
      else if (stat.isFile() && stat.size <= 65536) files[key] = hash(readFileSync(path))
      else files[key] = null // Record the violation without opening a link or an oversized file.
    }
  }
  visit('')
  return files
}

async function run(host, pair, state, manifest) {
  const { example, inventory, baseline, agyEager } = manifest
  const { exe, sha256 } = pair.group === 'baseline' ? baseline : manifest
  if (baseline && hash(readFileSync(exe)) !== sha256) throw new Error('Binary changed: ' + exe)
  const task = tasks.find(item => item.id === pair.task)
  mkdirSync(state)
  const cwd = mkdtempSync(join(tmpdir(), 'agyrs-trial-'))
  try {
    for (const [path, text] of Object.entries(task.files)) {
      mkdirSync(dirname(join(cwd, path)), { recursive: true })
      writeFileSync(join(cwd, path), text)
    }
    let prompt = task.prompt
    if (task.id === 'dedup') prompt += '本题的 JSON 只包含 changed 和 delays 两个字段。'
    if (example) {
      prompt = 'bench MCP 的调用示例为 ' + examples[example] + '。有该能力时请按示例调用，缺少时使用原生工具。\n' + prompt
    }
    if (inventory) {
      prompt = '项目文件清单：' + Object.keys(task.files).sort().join('、') + '。\n' + prompt
    }
    const spec = { host, group: pair.group, cwd, state, exe, agyEager, comparison: Boolean(baseline), task: { ...task, prompt } }
    const source = snapshot(cwd)
    const command = invocation(spec)
    const before = snapshot(cwd)
    save(join(state, 'initial.json'), {
      host, ...pair, cwd, source, before, promptHash: hash(command.args.at(-1)), ...(baseline && { exe, sha256 }),
    })
    const result = await launch(command, spec)
    const after = snapshot(cwd)
    const changes = [...new Set([...Object.keys(before), ...Object.keys(after)])]
      .filter(key => before[key] !== after[key])
    const allowed = task.id === 'eta' ? Object.keys(task.files) : []
    const inScope = changes.every(key => allowed.includes(key) && after[key] != null)
    const editPassed = task.id === 'eta' && inScope ? task.check(cwd) : null
    const help = join(profile, '.gemini/antigravity-cli/mcp/bench/instructions.md')
    let instructionsHash
    if (host === 'agy' && baseline) {
      try {
        const stat = lstatSync(help)
        if (stat.isFile() && stat.size <= 65536) instructionsHash = hash(readFileSync(help))
      } catch (error) {
        if (error.code !== 'ENOENT') throw error
      }
    }
    save(join(state, 'outcome.json'), { ...result, after, changes, inScope, editPassed, instructionsHash })
    console.log(host, pair.round, pair.task, pair.group, result.code, result.elapsedMs, editPassed ?? '')
  } finally {
    rmSync(cwd, { recursive: true, force: true, maxRetries: 5 })
  }
}

function binary(exe) {
  return {
    exe, sha256: hash(readFileSync(exe)),
    build: JSON.parse(execFileSync(exe, ['--build-info'], { encoding: 'utf8', windowsHide: true })),
  }
}

const { positionals, values: study } = parseArgs({
  allowPositionals: true, options: {
    example: { type: 'string' }, inventory: { type: 'string' },
    compare: { type: 'string' }, task: { type: 'string' }, 'agy-eager': { type: 'boolean' },
  },
})
const { example, inventory, compare, task } = study
const [action, directory, count = '1', seedText = '186'] = positionals
if (!directory || !['run', 'report'].includes(action) || positionals.length > 4 ||
    (action === 'report' && (positionals.length !== 2 || Object.keys(study).length)) ||
    ((task !== undefined || study['agy-eager']) && !compare) ||
    (compare !== undefined && (!compare.trim() || example !== undefined || inventory !== undefined)) ||
    (inventory !== undefined && (example !== undefined || !tasks.some(t => !t.capability && t.id === inventory))) ||
    (example !== undefined && !Object.hasOwn(examples, example))) {
  throw new Error('Expected run <new-directory> [rounds] [seed] [--example <capability> | --inventory <natural-task> | --compare <baseline-exe> [--task <id>] [--agy-eager]] or report <directory>')
}
const out = resolve(directory)
if (action === 'report') {
  report(out)
} else {
  const [major, minor] = process.versions.node.split('.').map(Number)
  if (major < 22 || (major === 22 && minor < 13) || major === 23 && minor < 5) {
    throw new Error('Node 22.13+ or 23.5+ required for the ETA oracle')
  }
  const rounds = Number(count)
  const seed = Number(seedText)
  if (!Number.isSafeInteger(rounds) || rounds < 1 || !Number.isInteger(seed) || seed >>> 0 !== seed) {
    throw new Error('Expected a positive round count and uint32 seed')
  }
  const exe = resolve(process.env.AGYRS_UNIFIED_BIN || join(root, 'target/release/agyrs.exe'))
  const order = plan(rounds, seed, study)
  const current = binary(exe)
  const baseline = compare ? binary(resolve(compare)) : undefined
  if (baseline?.sha256 === current.sha256) throw new Error('Expected distinct comparison binaries')
  let agyEager
  if (study['agy-eager']) {
    const eager = bin => loadToolManifest(bin.exe).defaultEager.filter(name => tools.includes(name)).sort()
    agyEager = eager(current)
    if (!agyEager.length || agyEager.join() !== eager(baseline).join()) {
      throw new Error('Expected the same non-empty Antigravity eager tool subset')
    }
  }
  const versions = preflight()
  const sources = ['benchmark', 'fixtures', 'hosts', 'server', 'events', 'trace', 'report'].map(name => name + '.mjs')
  sources.push('../../scripts/child-env.mjs', '../sandbox-env.mjs', '../shell-blackbox/client.mjs')
  sources.push('../../scripts/hygiene/manifest.mjs', '../../scripts/hygiene/source.mjs')
  const manifest = {
    rounds, seed, order, example, inventory, models, effort, versions, profile, node: process.version,
    head: execFileSync('git', ['rev-parse', 'HEAD'], { cwd: root, encoding: 'utf8' }).trim(),
    ...current, baseline, task, agyEager,
    ...(baseline && { runtime, collectionDir: out }),
    sources: Object.fromEntries(sources.map(name => [name, hash(readFileSync(join(here, name)))])),
  }
  mkdirSync(dirname(out), { recursive: true })
  mkdirSync(out)
  save(join(out, 'plan.json'), manifest)
  const results = await Promise.allSettled(Object.keys(models).map(async host => {
    for (const [i, pair] of order.entries()) {
      await run(host, pair, join(out, host + '-' + i), manifest)
    }
  }))
  const changed = sources.filter(name => hash(readFileSync(join(here, name))) !== manifest.sources[name])
  if (hash(readFileSync(exe)) !== manifest.sha256) changed.push(exe)
  if (baseline && hash(readFileSync(baseline.exe)) !== baseline.sha256) changed.push(baseline.exe)
  save(join(out, 'inputs.json'), { changed })
  for (const result of results) if (result.status === 'rejected') throw result.reason
  report(out)
}
