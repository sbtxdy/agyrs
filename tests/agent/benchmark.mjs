import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import {
  existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, writeFileSync,
} from 'node:fs'
import { rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { isDeepStrictEqual } from 'node:util'
import { parseStudyArgs } from './cli.mjs'
import { tasks } from './fixtures.mjs'
import { surfaceTasks } from './surface-tasks.mjs'
import { groups, pluginGroups, repoGroups, surfaces } from './surface.mjs'
import { pluginInputs } from './plugins.mjs'
import { repositoryInputs, verifyRepositoryTask } from './repositories.mjs'
import { studyTasks, repoModules } from './study-tasks.mjs'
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

function selectedGroups({ plugins, repos, surface }) {
  return plugins ? pluginGroups : repos ? repoGroups : surface ? groups : null
}

function plan(rounds, seed, study) {
  const { example, inventory, compare, task, surface, repos } = study
  const ids = compare ? comparisonTasks(task) : null
  const selected = repos ? studyTasks : surface ? surfaceTasks : tasks.filter(t => ids ? ids.includes(t.id) :
    (!example || t.capability === example) && (!inventory || t.id === inventory))
  const pairs = selected.flatMap(({ id, capability }) =>
    (selectedGroups(study) ?? ['full', compare ? 'baseline' : capability ? 'no-' + capability : 'native']).map(group => ({ task: id, group })))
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

function snapshot(cwd, maxBytes) {
  const files = Object.create(null)
  function visit(dir) {
    for (const name of readdirSync(join(cwd, dir))) {
      const key = dir ? dir + '/' + name : name
      const path = join(cwd, key)
      const stat = lstatSync(path)
      if (stat.isDirectory()) visit(key)
      else if (stat.isFile() && stat.size <= maxBytes) files[key] = hash(readFileSync(path))
      else files[key] = null // Record the violation without opening a link or an oversized file.
    }
  }
  visit('')
  // Match the plain object replay reads from JSON, even for a file named __proto__.
  return { ...files }
}

const deferredCleanup = []
const removeTrial = cwd => rm(cwd, { recursive: true, force: true, maxRetries: 6, retryDelay: 250 })

async function run(host, pair, state, manifest, inputs) {
  const { example, inventory, baseline, agyEager } = manifest
  const { exe, sha256 } = pair.group === 'baseline' ? baseline : manifest
  if ((baseline || manifest.surface) && hash(readFileSync(exe)) !== sha256) throw new Error('Binary changed: ' + exe)
  const surface = manifest.surface?.[host][pair.group]
  const task = (inputs ? studyTasks : surface ? surfaceTasks : tasks).find(item => item.id === pair.task)
  const repo = manifest.repositories?.[task.repo]
  const maxBytes = repo ? 4 * 1024 * 1024 : 65536
  mkdirSync(state)
  const cwd = mkdtempSync(join(tmpdir(), 'agyrs-trial-'))
  const identity = lstatSync(cwd, { bigint: true })
  try {
    for (const [path, text] of Object.entries(repo ? inputs.files[task.repo] : task.files)) {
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
    const spec = { host, group: pair.group, cwd, state, exe, surface, agyEager: surface?.eager ?? agyEager,
      plugins: manifest.plugins, cacheTools: manifest.surface?.agy[manifest.plugins ? 'candidate' : 'full'].names,
      comparison: Boolean(baseline), task: { ...task, prompt } }
    const source = snapshot(cwd, maxBytes)
    const command = invocation(spec)
    const before = host === 'agy' && pair.group !== 'native' && !manifest.plugins ? snapshot(cwd, maxBytes) : source
    save(join(state, 'initial.json'), {
      ...(manifest.plugins && { pluginServer: command.pluginServer ?? null }),
      host, ...pair, cwd, source, before, promptHash: hash(command.args.at(-1)), ...((baseline || surface) && { exe, sha256 }),
    })
    const result = await launch(command, spec)
    const after = snapshot(cwd, maxBytes)
    const changes = [...new Set([...Object.keys(before), ...Object.keys(after)])]
      .filter(key => before[key] !== after[key])
    const allowed = task.allowed ?? (task.id === 'eta' ? Object.keys(task.files) : [])
    const inScope = changes.every(key => allowed.includes(key) && after[key] != null)
    let editPassed = null
    if (allowed.length && inScope) editPassed = repo ? verifyRepositoryTask(task, repo, before, after) : task.check(cwd)
    const help = join(profile, '.gemini/antigravity-cli/mcp', manifest.plugins ? 'agyrs_agyrs' : 'bench', 'instructions.md')
    let instructionsHash
    if (host === 'agy' && (baseline || surface)) {
      try {
        const stat = lstatSync(help)
        if (stat.isFile() && stat.size <= 65536) instructionsHash = hash(readFileSync(help))
      } catch (error) {
        if (error.code !== 'ENOENT') throw error
      }
    }
    save(join(state, 'outcome.json'), { ...result, after, changes, inScope, editPassed, instructionsHash })
    if (surface && (result.code !== 0 || result.timedOut)) {
      const last = readFileSync(join(state, 'events.jsonl'), 'utf8').trim().split('\n').at(-1)
      if (host !== 'agy' || result.timedOut || result.code !== 3 || !last ||
          JSON.parse(last).result?.finished_reason !== 'print_timeout') throw new Error('Check host failure in ' + state)
    }
    console.log(host, pair.round, pair.task, pair.group, result.code, result.elapsedMs, editPassed ?? '')
  } finally {
    try {
      await removeTrial(cwd)
    } catch (error) {
      if (process.platform !== 'win32' || !['EPERM', 'EBUSY', 'ENOTEMPTY'].includes(error.code)) throw error
      // A host can exit before Windows releases its handles. Keep the recorded trial.
      console.warn('Retrying trial cleanup after collection:', cwd, error.message)
      deferredCleanup.push({ cwd, identity })
    }
  }
}

function binary(exe) {
  return {
    exe, sha256: hash(readFileSync(exe)),
    build: JSON.parse(execFileSync(exe, ['--build-info'], { encoding: 'utf8', windowsHide: true })),
  }
}

const usage = [
  'node tests/agent/benchmark.mjs run <new-directory> [rounds] [seed] [study]',
  'node tests/agent/benchmark.mjs resume <directory> [rounds] [seed] --surface --repos <directory> [--plugins <stage>]',
  'node tests/agent/benchmark.mjs report <directory>',
  '',
  'Choose at most one study for run',
  '  --surface [--repos <directory> [--plugins <stage>]]',
  '  --example <capability>',
  '  --inventory <natural-task>',
  '  --compare <baseline-exe> [--task <id>] [--agy-eager]',
  'Run and resume use live model quota. Resume requires the original repository study arguments.',
  'Report replays the saved evidence offline.',
].join('\n')
const { positionals, values: study } = parseStudyArgs(usage, {
  plugins: { type: 'string' }, repos: { type: 'string' }, surface: { type: 'boolean' },
  example: { type: 'string' }, inventory: { type: 'string' },
  compare: { type: 'string' }, task: { type: 'string' }, 'agy-eager': { type: 'boolean' },
})
const { example, inventory, compare, task } = study
const [action, directory, count = '1', seedText = '186'] = positionals
if (!directory?.trim() || !['run', 'resume', 'report'].includes(action) || positionals.length > 4 ||
    (action === 'resume' && !study.repos) ||
    (action === 'report' && (positionals.length !== 2 || Object.keys(study).length)) ||
    (study.repos !== undefined && (!study.surface || !study.repos.trim())) ||
    (study.plugins !== undefined && (!study.repos || !study.plugins.trim())) ||
    (study.surface && Object.keys(study).length !== (study.plugins ? 3 : study.repos ? 2 : 1)) ||
    ((task !== undefined || study['agy-eager']) && !compare) ||
    (compare !== undefined && (!compare.trim() || example !== undefined || inventory !== undefined)) ||
    (inventory !== undefined && (example !== undefined || !tasks.some(t => !t.capability && t.id === inventory))) ||
    (example !== undefined && !Object.hasOwn(examples, example))) {
  console.error(usage)
  process.exit(1)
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
  const inputs = study.repos ? repositoryInputs(resolve(study.repos), studyTasks) : undefined
  const versions = preflight()
  const sources = ['benchmark', 'cli', 'fixtures', 'hosts', 'server', 'events', 'trace', 'report'].map(name => name + '.mjs')
  sources.push('../../scripts/child-env.mjs', '../sandbox-env.mjs', '../shell-blackbox/client.mjs')
  sources.push('../../scripts/hygiene/manifest.mjs', '../../scripts/hygiene/source.mjs')
  sources.push('surface.mjs', 'surface-tasks.mjs', 'plugins.mjs')
  if (study.surface) sources.push('../../plugin/mcp_config.template.json')
  if (inputs) sources.push(...repoModules.map(name => name + '.mjs'))
  const surface = study.surface ? surfaces(exe, selectedGroups(study)) : undefined
  const packages = () => pluginInputs(resolve(study.plugins), profile, exe, surface)
  const manifest = {
    plugins: study.plugins ? packages() : undefined,
    repositories: inputs?.repositories,
    surface,
    rounds, seed, order, example, inventory, models, effort, versions, profile, node: process.version,
    head: execFileSync('git', ['rev-parse', 'HEAD'], { cwd: root, encoding: 'utf8' }).trim(),
    ...current, baseline, task, agyEager,
    ...((baseline || study.surface) && { runtime, collectionDir: out }),
    sources: Object.fromEntries(sources.map(name => [name, hash(readFileSync(join(here, name)))])),
  }
  let receipt = 'inputs.json'
  const offsets = { agy: 0 }
  if (action === 'resume') {
    const read = name => JSON.parse(readFileSync(join(out, name), 'utf8'))
    const first = read('plan.json')
    // Allow changes to the loop and offline scoring. Pin every input used by a model.
    const driver = ['benchmark.mjs', 'events.mjs', 'trace.mjs']
    const normalized = JSON.parse(JSON.stringify(manifest))
    for (const name of driver) normalized.sources[name] = first.sources[name]
    if (!isDeepStrictEqual(first, normalized)) throw new Error('Resume inputs differ from original study')
    let index = 1
    while (existsSync(join(out, 'resume-' + index + '.json'))) {
      if (!isDeepStrictEqual(read(receipt).changed, [])) throw new Error('Unverified previous inputs')
      receipt = 'resume-' + index++ + '-inputs.json'
    }
    if (!isDeepStrictEqual(read(receipt).changed, [])) throw new Error('Unverified previous inputs')
    for (const host of Object.keys(models)) {
      for (const i of order.keys()) {
        const dir = join(out, host + '-' + i)
        if (!existsSync(dir)) continue
        if (i !== offsets[host] || !existsSync(join(dir, 'outcome.json'))) throw new Error('Incomplete trial ' + dir)
        offsets[host]++
      }
    }
    if (Object.values(offsets).every(n => n === order.length)) throw new Error('All trials collected')
    save(join(out, 'resume-' + index + '.json'), { offsets, sources: manifest.sources })
    receipt = 'resume-' + index + '-inputs.json'
  } else {
    mkdirSync(dirname(out), { recursive: true })
    mkdirSync(out)
    save(join(out, 'plan.json'), manifest)
  }
  const results = await Promise.allSettled(Object.keys(models).map(async host => {
    for (const [i, pair] of order.entries()) {
      if (i < offsets[host]) continue
      await run(host, pair, join(out, host + '-' + i), manifest, inputs)
    }
  }))
  const changed = sources.filter(name => hash(readFileSync(join(here, name))) !== manifest.sources[name])
  if (manifest.plugins && !isDeepStrictEqual(packages(), manifest.plugins)) changed.push('plugin assets')
  if (hash(readFileSync(exe)) !== manifest.sha256) changed.push(exe)
  if (baseline && hash(readFileSync(baseline.exe)) !== baseline.sha256) changed.push(baseline.exe)
  save(join(out, receipt), { changed })
  const cleanup = await Promise.allSettled(deferredCleanup.map(async ({ cwd, identity }) => {
    const dir = lstatSync(cwd, { bigint: true, throwIfNoEntry: false })
    if (!dir) return
    if (!dir.isDirectory() || dir.dev !== identity.dev || dir.ino !== identity.ino) {
      throw new Error('Refusing to remove replaced trial directory ' + cwd)
    }
    await removeTrial(cwd)
  }))
  const errors = [...results, ...cleanup].filter(result => result.status === 'rejected').map(result => result.reason)
  if (errors.length) throw new AggregateError(errors, 'Benchmark collection or cleanup failed')
  report(out)
}
