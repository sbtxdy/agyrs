import assert from 'node:assert/strict'
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, isAbsolute, join, relative } from 'node:path'
import test from 'node:test'
import { digest } from './experiment-core.mjs'
import { prepareExperimentStage } from './experiment-stage.mjs'
import { renderCodeIntelSkill } from './reading.mjs'

const support = ['tests/sandbox-env.mjs', 'tests/shell-blackbox/client.mjs', 'scripts/child-env.mjs',
  'scripts/antigravity-rules.mjs', 'scripts/hygiene/source.mjs', 'scripts/hygiene/manifest.mjs',
  'plugin/mcp_config.template.json', 'tests/agent/cli.mjs']
const tools = ['batch_search', 'apply_edits', 'quick_outline', 'read_slices', 'checkpoint', 'analyze',
  'rename_symbol', 'inspect', 'code_actions', 'trace', 'verify_delta', 'changes', 'exec', 'exec_batch', 'log_read']
const eager = ['batch_search', 'apply_edits', 'read_slices', 'exec']
const skillSource = '---\nname: agyrs-code-intel\ndescription: fixture\n---\n\n## `read_slices` — Targeted reads\n' +
  '<!-- agyrs:host=antigravity -->\n- Pass `resume request` JSON verbatim.\n<!-- agyrs:end -->\nshared text\n'
const rulesSource = '# routing\n- `batch_search` search\n- `quick_outline` outline\n- `read_slices` read\n- `exec` keep\n'

function hashes(root) {
  const result = {}
  function visit(dir) {
    for (const name of readdirSync(dir).sort()) {
      const file = join(dir, name)
      if (lstatSync(file).isDirectory()) visit(file)
      else result[relative(root, file)] = digest(readFileSync(file))
    }
  }
  visit(root)
  return result
}

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), 'agyrs-experiment-stage-'))
  t.after(() => rmSync(root, { recursive: true, force: true, maxRetries: 5 }))
  function put(path, bytes) {
    mkdirSync(dirname(path), { recursive: true })
    writeFileSync(path, bytes, { flag: 'wx' })
    return path
  }
  const baseline = join(root, 'plugin-01')
  const sourceRoot = join(root, 'source')
  const agy = join(baseline, 'antigravity/agyrs')
  const hookBinary = 'frozen engine'
  const assets = {
    'plugin.json': '{}\n', 'hooks.json': '{"hooks":{}}\n',
    'rules/AGENTS.md': rulesSource,
    'skills/agyrs-code-intel/SKILL.md': renderCodeIntelSkill(skillSource, 'antigravity', tools),
    'skills/agyrs-edit-shell/SKILL.md': 'keep shell\r\n', 'assets/logo.svg': '<svg/>\n', 'LICENSE': 'keep license\n',
  }
  for (const [file, bytes] of Object.entries(assets)) put(join(agy, file), bytes)
  put(join(agy, 'mcp_config.json'), JSON.stringify({ mcpServers: { agyrs: { tools: Object.fromEntries(eager.map(name => [name, { eager: true }])) } } }))
  put(join(agy, 'bin/agyrs.exe'), hookBinary)
  put(join(agy, '.rules-sha256'), 'frozen metadata\n')
  put(join(agy, 'extra.bin'), Buffer.from([0, 239, 187, 191, 13, 10, 255]))
  put(join(baseline, 'agyrs.exe'), hookBinary)
  for (const file of [...support, 'tests/agent/experiment.mjs', 'tests/agent/reading.mjs']) put(join(sourceRoot, file), '// ' + file + '\n')
  put(join(sourceRoot, 'tests/agent/component-probe.mjs'), 'throw new Error("archived component probe")')
  put(join(sourceRoot, 'skills/agyrs-code-intel/SKILL.md'), skillSource)
  put(join(sourceRoot, 'plugin/rules/AGENTS.windows.md'), rulesSource)
  const agyBin = put(join(root, 'cli/agy.exe'), 'agy fixture')
  const node = put(join(root, 'node.exe'), 'node fixture')
  const surface = { agy: { candidate: { names: tools, eager } } }
  let checks = 0
  const dependencies = { nodeExe: node,
    preflight: (...args) => { checks++; assert.deepEqual(args, [agyBin]); return { agy: '1.6.7' } },
    surfaces: (exe, groups) => { assert.equal(exe, join(baseline, 'agyrs.exe')); assert.deepEqual(groups, ['native', 'previous', 'candidate']); return surface },
    sourceHead: () => '1'.repeat(40) }
  return { root, baseline, sourceRoot, agy, agyBin, node, dependencies, checks: () => checks,
    options: { out: join(root, 'new-stage'), baseline, sourceRoot, agyBin } }
}

test('fixture preparation changes only two package texts and pins the frozen runner and actual executables', async t => {
  const f = fixture(t)
  const original = hashes(f.baseline)
  const stage = await prepareExperimentStage(f.options, f.dependencies)
  assert.equal(f.checks(), 1)
  assert.equal(stage.reading, 'narrow')
  assert.match(readFileSync(join(stage.optimizedAgy.dir, 'rules/AGENTS.md'), 'utf8'), /`radius:8`/)
  assert.deepEqual(hashes(f.baseline), original)
  assert.deepEqual(Object.keys(stage.plugins), ['agy'])
  assert.equal(stage.plugins.agy.dir, f.agy)
  assert.equal(stage.optimizedAgy.dir, join(f.options.out, 'packages/optimized'))
  const before = hashes(f.agy), after = hashes(stage.optimizedAgy.dir)
  assert.deepEqual(Object.keys(after), Object.keys(before))
  assert.deepEqual(Object.keys(before).filter(file => before[file] !== after[file]), ['rules/AGENTS.md', 'skills/agyrs-code-intel/SKILL.md'].map(file => file.replaceAll('/', process.platform === 'win32' ? '\\' : '/')))
  assert.equal(stage.optimizedAgy.config, stage.plugins.agy.config)
  assert.equal(existsSync(join(f.options.out, 'runner/tests/agent/component-probe.mjs')), false)
  assert.equal(stage.frozenRunner, join(f.options.out, 'runner/tests/agent/experiment.mjs'))
  for (const file of [...support, 'tests/agent/experiment.mjs', 'tests/agent/reading.mjs']) {
    const frozen = join(f.options.out, 'runner', file)
    assert.deepEqual(readFileSync(frozen), readFileSync(join(f.sourceRoot, file)))
    assert.equal(stage.files[frozen], digest(readFileSync(frozen)))
    assert.equal(stage.sourceHashes[join(f.sourceRoot, file)], stage.files[frozen])
  }
  for (const file of [stage.exe, f.node, f.agyBin, join(f.agy, 'bin/agyrs.exe')]) assert.equal(stage.files[file], digest(readFileSync(file)))
  for (const [file, hash] of Object.entries(stage.files)) { assert.ok(isAbsolute(file)); assert.equal(digest(readFileSync(file)), hash) }
  assert.equal(stage.sourceHead, '1'.repeat(40))
  assert.deepEqual(stage.versions, { agy: '1.6.7' })
  assert.deepEqual(JSON.parse(readFileSync(stage.stagePath, 'utf8')), stage)
})

test('explicit reading choices are recorded and select both optimized texts', async t => {
  for (const [reading, rule, skill] of [
    ['batch', /must batch all known/, /Separate calls in one turn/],
    ['parallel', /Send independent batches/, /Prefer a hit line with a small radius/],
  ]) {
    const f = fixture(t)
    const stage = await prepareExperimentStage({ ...f.options, reading }, f.dependencies)
    assert.equal(JSON.parse(readFileSync(stage.stagePath, 'utf8')).reading, reading)
    assert.match(readFileSync(join(stage.optimizedAgy.dir, 'rules/AGENTS.md'), 'utf8'), rule)
    assert.match(readFileSync(join(stage.optimizedAgy.dir, 'skills/agyrs-code-intel/SKILL.md'), 'utf8'), skill)
  }
})

test('invalid reading choices fail before any CLI probes or writes', async t => {
  const f = fixture(t)
  for (const reading of ['', 'unknown', 'toString', null, ['narrow']]) {
    await assert.rejects(prepareExperimentStage({ ...f.options, reading }, f.dependencies), /Expected --reading/)
  }
  assert.equal(f.checks(), 0)
  assert.equal(existsSync(f.options.out), false)
})

test('a lazy baseline explains the required preload settings before staging', async t => {
  const f = fixture(t)
  writeFileSync(join(f.agy, 'mcp_config.json'), JSON.stringify({ mcpServers: { agyrs: {} } }))
  await assert.rejects(prepareExperimentStage(f.options, f.dependencies), /four default eager tools/)
  assert.equal(existsSync(f.options.out), false)
})

test('fixture preparation rejects a mismatched Antigravity hook executable before staging', async t => {
  const f = fixture(t)
  writeFileSync(join(f.agy, 'bin/agyrs.exe'), 'other engine')
  await assert.rejects(prepareExperimentStage(f.options, f.dependencies), /Inconsistent staged/)
  assert.equal(existsSync(f.options.out), false)
})

test('an existing output is rejected before CLI probes or writes', async t => {
  const f = fixture(t)
  mkdirSync(f.options.out)
  writeFileSync(join(f.options.out, 'keep'), 'original')
  await assert.rejects(prepareExperimentStage(f.options, f.dependencies), /Output already exists/)
  assert.equal(f.checks(), 0)
  assert.deepEqual(readdirSync(f.options.out), ['keep'])
  assert.equal(readFileSync(join(f.options.out, 'keep'), 'utf8'), 'original')
})


test('a version mismatch leaves the proposed output uncreated', async t => {
  const f = fixture(t)
  await assert.rejects(prepareExperimentStage(f.options, { ...f.dependencies,
    preflight: () => ({ agy: '1.6.8' }) }), /Expected agy 1\.6\.7/)
  assert.equal(existsSync(f.options.out), false)
})
