import { execFileSync } from 'node:child_process'
import { lstatSync, mkdirSync, readFileSync, readdirSync, realpathSync, writeFileSync } from 'node:fs'
import { basename, dirname, join, relative, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'
import { isDeepStrictEqual } from 'node:util'
import { parseStudyArgs } from './cli.mjs'
import { renderToolRules } from '../../scripts/antigravity-rules.mjs'
import { digest, inside } from './experiment-core.mjs'
import { preflight, profile } from './hosts.mjs'
import { pluginInputs } from './plugins.mjs'
import { readingTemplates, renderCodeIntelSkill, validateReading } from './reading.mjs'
import { pluginGroups, surfaces } from './surface.mjs'

const sourceDefault = fileURLToPath(new URL('../../', import.meta.url))
const requiredAgyVersion = '1.6.7'
const optimizedTexts = ['rules/AGENTS.md', 'skills/agyrs-code-intel/SKILL.md']
const supportFiles = ['tests/sandbox-env.mjs', 'tests/shell-blackbox/client.mjs',
  'scripts/child-env.mjs', 'scripts/antigravity-rules.mjs', 'scripts/hygiene/source.mjs',
  'scripts/hygiene/manifest.mjs', 'plugin/mcp_config.template.json']
const hashFile = file => digest(readFileSync(file))
const readJson = file => JSON.parse(readFileSync(file, 'utf8'))
const writeNew = (file, bytes) => {
  mkdirSync(dirname(file), { recursive: true })
  writeFileSync(file, bytes, { flag: 'wx' })
}

function treeHashes(root) {
  const result = {}
  function visit(dir) {
    for (const name of readdirSync(dir).sort()) {
      const file = join(dir, name)
      const stat = lstatSync(file)
      if (stat.isSymbolicLink()) throw new Error('Cannot freeze a linked package entry ' + file)
      if (stat.isDirectory()) visit(file)
      else if (stat.isFile()) result[relative(root, file).split(sep).join('/')] = hashFile(file)
      else throw new Error('Expected a regular package file ' + file)
    }
  }
  visit(root)
  return result
}

export function copyOptimizedAgy({ plugin, destination, tools, rules, skill }) {
  if (inside(plugin.dir, destination)) throw new Error('Optimized output must be outside the baseline package')
  const before = treeHashes(plugin.dir)
  if (optimizedTexts.some(file => !(file in before))) throw new Error('Missing baseline reading assets')
  const replacements = {
    [optimizedTexts[0]]: renderToolRules(rules, tools, false),
    [optimizedTexts[1]]: renderCodeIntelSkill(skill, 'antigravity', tools),
  }
  if (Buffer.byteLength(replacements[optimizedTexts[0]]) > 3000) throw new Error('Optimized rules exceed the existing byte budget')
  mkdirSync(dirname(destination), { recursive: true })
  mkdirSync(destination)
  for (const [file, expected] of Object.entries(before)) {
    const bytes = readFileSync(join(plugin.dir, file))
    if (digest(bytes) !== expected) throw new Error('Baseline changed while copying ' + file)
    writeNew(join(destination, file), replacements[file] ?? bytes)
  }
  const after = treeHashes(destination)
  const changed = Object.keys(before).filter(file => before[file] !== after[file]).sort()
  if (!isDeepStrictEqual(Object.keys(before), Object.keys(after)) || !isDeepStrictEqual(changed, optimizedTexts)) {
    throw new Error('Expected exactly the two optimized reading texts to change')
  }
  if (!isDeepStrictEqual(treeHashes(plugin.dir), before)) throw new Error('Baseline changed during optimization')
  return { plugin: { ...plugin, dir: destination,
    files: Object.fromEntries(Object.keys(plugin.files).map(file => [file, after[file]])),
    config: after['mcp_config.json'] }, files: after }
}

// Dependencies are injectable for fixture tests. The CLI always uses the real readers and preflight.
export async function prepareExperimentStage({ out, baseline, sourceRoot = sourceDefault, agyBin, reading = 'narrow' }, dependencies = {}) {
  validateReading(reading)
  if (![out, baseline, sourceRoot, agyBin].every(value => typeof value === 'string' && value.length)) throw new TypeError('Expected output, baseline, source root and agy executable paths')
  out = resolve(out)
  if (lstatSync(out, { throwIfNoEntry: false })) throw new Error('Output already exists ' + out)
  out = join(realpathSync.native(dirname(out)), basename(out))
  baseline = realpathSync.native(resolve(baseline))
  sourceRoot = realpathSync.native(resolve(sourceRoot))
  agyBin = realpathSync.native(resolve(agyBin))
  if (inside(baseline, out)) throw new Error('Output must be outside the frozen baseline')
  const node = resolve(dependencies.nodeExe ?? process.execPath)
  const exe = join(baseline, 'agyrs.exe')
  const executableHashes = Object.fromEntries([exe, agyBin, node].map(file => [file, hashFile(file)]))
  const versions = await (dependencies.preflight ?? preflight)(agyBin)
  const found = typeof versions.agy === 'string' ? versions.agy.match(/\b\d+\.\d+\.\d+\b/g) : []
  if (found?.length !== 1 || found[0] !== requiredAgyVersion) throw new Error('Expected agy ' + requiredAgyVersion)
  const surface = (dependencies.surfaces ?? surfaces)(exe, pluginGroups)
  const plugins = pluginInputs(baseline, profile, exe, surface)
  if (inside(realpathSync.native(plugins.agy.dir), out)) throw new Error('Output must be outside original plugin directories')
  const sourceHead = (dependencies.sourceHead ?? (root => execFileSync('git', ['-C', root, 'rev-parse', 'HEAD'], {
    encoding: 'utf8', windowsHide: true,
  }).trim()))(sourceRoot)
  const sources = [...readdirSync(join(sourceRoot, 'tests/agent')).filter(name =>
    name.endsWith('.mjs') && !name.endsWith('.test.mjs') && !name.startsWith('component-')).sort()
    .map(name => 'tests/agent/' + name), ...supportFiles]
  if (!sources.includes('tests/agent/experiment.mjs')) throw new Error('Missing experiment runner')
  const inputs = [...sources, 'skills/agyrs-code-intel/SKILL.md', 'plugin/rules/AGENTS.windows.md']
  const sourceHashes = Object.fromEntries(inputs.map(file => [join(sourceRoot, file), hashFile(join(sourceRoot, file))]))
  const files = { ...executableHashes }
  function pin(file, expected) {
    file = resolve(file)
    const actual = hashFile(file)
    const real = realpathSync.native(file)
    if ((expected && actual !== expected) || (files[file] && files[file] !== actual) || (files[real] && files[real] !== actual)) {
      throw new Error('Pinned input changed ' + file)
    }
    files[file] = actual
    files[real] = actual
  }
  for (const [file, hash] of Object.entries(treeHashes(plugins.agy.dir))) pin(join(plugins.agy.dir, file), hash)
  for (const [file, hash] of Object.entries(plugins.agy.files)) pin(join(plugins.agy.dir, file), hash)
  pin(join(plugins.agy.dir, 'mcp_config.json'), plugins.agy.config)
  for (const file of [exe, agyBin, node]) pin(file)
  mkdirSync(out)
  const runnerRoot = join(out, 'runner')
  for (const file of sources) {
    const bytes = readFileSync(join(sourceRoot, file))
    if (digest(bytes) !== sourceHashes[join(sourceRoot, file)]) throw new Error('Source changed while freezing ' + file)
    const target = join(runnerRoot, file)
    writeNew(target, bytes)
    pin(target, digest(bytes))
  }
  const templates = readingTemplates({ reading,
    rules: readFileSync(join(sourceRoot, 'plugin/rules/AGENTS.windows.md'), 'utf8'),
    skill: readFileSync(join(sourceRoot, 'skills/agyrs-code-intel/SKILL.md'), 'utf8') })
  const optimized = copyOptimizedAgy({ plugin: plugins.agy, destination: join(out, 'packages/optimized'),
    tools: surface.agy.candidate.names, ...templates })
  for (const [file, hash] of Object.entries(optimized.files)) pin(join(optimized.plugin.dir, file), hash)
  for (const [file, hash] of Object.entries({ ...sourceHashes, ...files })) {
    if (hashFile(file) !== hash) throw new Error('Input changed before stage publication ' + file)
  }
  const stage = { exe, sha256: files[exe], plugins, optimizedAgy: optimized.plugin, reading, surface, versions, files,
    frozenRunner: join(runnerRoot, 'tests/agent/experiment.mjs'), stagePath: join(out, 'stage.json'),
    sourceRoot, sourceHead, sourceHashes, agyBin,
    executables: { node, agyBin } }
  writeNew(stage.stagePath, JSON.stringify(stage, null, 2) + '\n')
  return stage
}

async function main() {
  const usage = [
    'node tests/agent/experiment-stage.mjs prepare <new-directory> --baseline <stage> --agy-bin <agy.exe> [--reading batch|parallel|narrow]',
    'Use agy ' + requiredAgyVersion + ' and a stage containing agyrs.exe and antigravity/agyrs.',
    'The JSON result contains the stage manifest path (stage) and the executable script path (frozenRunner).',
  ].join('\n')
  const { positionals, values } = parseStudyArgs(usage, {
    baseline: { type: 'string' }, 'agy-bin': { type: 'string' }, reading: { type: 'string' },
  })
  if (positionals.length !== 2 || positionals[0] !== 'prepare' || !positionals[1].trim() ||
      !values.baseline?.trim() || !values['agy-bin']?.trim()) {
    console.error(usage)
    process.exitCode = 1
    return
  }
  const stage = await prepareExperimentStage({ out: positionals[1], baseline: values.baseline,
    agyBin: values['agy-bin'], reading: values.reading })
  console.log(JSON.stringify({ stage: stage.stagePath, frozenRunner: stage.frozenRunner }))
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) await main()
