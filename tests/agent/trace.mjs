import { createHash } from 'node:crypto'
import { existsSync, readFileSync, writeFileSync } from 'node:fs'
import { isAbsolute, join, relative, resolve, sep } from 'node:path'
import { isDeepStrictEqual } from 'node:util'
import { parseEvents, sourceLine } from './events.mjs'
import { tasks } from './fixtures.mjs'
import { profile, promptFor, registration, tools } from './hosts.mjs'
import { pluginActivity } from './plugins.mjs'
import { summarize, summarizeSurface } from './report.mjs'
import { surfaceTasks } from './surface-tasks.mjs'
import { pluginGroups, repoGroups } from './surface.mjs'
import { studyTasks, repoModules } from './study-tasks.mjs'
import { verifyRepositoryTask } from './repositories.mjs'

const read = path => JSON.parse(readFileSync(path, 'utf8'))
const hash = data => createHash('sha256').update(data).digest('hex')
const capabilities = tasks.map(t => t.capability).filter(Boolean)

function lines(path, errors) {
  const events = []
  for (const line of readFileSync(path, 'utf8').split('\n')) {
    if (!line.trim()) continue
    try {
      events.push(JSON.parse(line))
    } catch {
      errors.push('Malformed event')
    }
  }
  return events
}

function checkEvidence(group, evidence, operations, errors, surface, service) {
  const names = surface?.names ?? tools
  const catalog = evidence.filter(e => e.kind === 'list')
  const calls = evidence.filter(e => e.kind === 'call')
  const expected = capabilities.filter(name => group !== 'no-' + name)
  if (group === 'native') {
    if (evidence.length || operations.some(op => op.server)) errors.push('MCP in native group')
  } else if (!catalog.length || catalog.some(e => !isDeepStrictEqual(names, e.tools) ||
      (surface ? !Number.isSafeInteger(e.schemaBytes) || e.schemaBytes <= 0 || !e.instructions?.trim()
        : !isDeepStrictEqual(expected, e.capabilities)))) {
    errors.push('Missing or incorrect MCP catalog')
  }
  if (service !== 'bench' && group !== 'native') {
    if (catalog.some(e => !isDeepStrictEqual(e.eager, surface.eager))) errors.push('Plugin preload mismatch')
    const sessions = evidence.filter(e => e.kind === 'ipc')
    if (sessions.length !== 1 || !Number.isSafeInteger(sessions[0].pid) || sessions[0].pid <= 0) {
      errors.push('Missing or ambiguous plugin IPC registration')
    }
  }
  if (operations.some(op => op.server && op.server !== service)) errors.push('Unexpected MCP server')
  if (operations.some(op => /\bagyrs(?:\.exe)?(?=["'\s]|$)/i.test(op.command ?? ''))) {
    errors.push('Direct agyrs CLI use')
  }
  if (calls.some(e => e.ok && (!names.includes(e.tool) || group === 'no-' + e.action))) {
    errors.push('Disabled call succeeded')
  }
  if (calls.some(e => e.hit && (!e.ok || !expected.includes(e.hit) ||
      (e.hit === 'dedup' ? e.tool !== 'read_slices' : e.tool !== 'analyze' || e.action !== e.hit)))) {
    errors.push('Invalid capability hit')
  }
  // A host can fail before dispatch. Successful calls must agree in both traces,
  // even when the host finishes parallel requests out of order.
  const key = item => [item.tool ?? item.name, item.action].join('/')
  const fromHost = operations.filter(op => op.server === service && !op.failed).map(key).sort()
  const fromServer = calls.filter(e => e.ok).map(key).sort()
  if (!isDeepStrictEqual(fromHost, fromServer)) errors.push('MCP success evidence mismatch')
  return calls
}

function checkScope({ cwd, group, host, task, surface, plugins, profile: collectedProfile = profile }, operations, errors, instructions) {
  // Antigravity exposes MCP help as individual JSON files outside the checkout.
  const help = join(collectedProfile, '.gemini/antigravity-cli/mcp', plugins ? 'agyrs_agyrs' : 'bench')
  for (const op of operations) {
    if (op.failed) continue
    if (!surface && host === 'agy' && op.name === 'run_command') errors.push('Unexpected terminal command')
    if (['web_search', 'web_search_call', 'search_web', 'read_url_content', 'invoke_subagent',
      'collab_tool_call', 'open_browser_url', 'browser_subagent'].includes(op.name)) {
      errors.push('Unexpected network or delegated operation')
    }
    const paths = op.changes?.map(change => change.path) ?? []
    for (const [name, value] of Object.entries(op.parameters ?? {})) {
      if (/(?:paths?|directory|folder|cwd)$/i.test(name)) {
        for (const path of [value].flat()) if (typeof path === 'string') paths.push(path)
      }
    }
    for (const path of paths) {
      const absolute = resolve(cwd, path)
      const rel = relative(cwd, absolute)
      if (['file_change', 'edit_file', 'write_file'].includes(op.name) &&
          !(surface?.allowed ?? (task === 'eta' ? ['api.js', 'view.js'] : [])).includes(rel.split(sep).join('/'))) {
        errors.push('Unexpected edit target')
      }
      if (!isAbsolute(rel) && rel !== '..' && !rel.startsWith('..' + sep)) continue
      if (host === 'agy' && group !== 'native' && op.name === 'read_file') {
        if (plugins && Object.keys(plugins.agy.files).some(name => (name.startsWith('skills/') || name === 'rules/AGENTS.md') &&
            !relative(join(plugins.agy.target, name), absolute))) continue
        if ((surface?.names ?? tools).some(name => !relative(join(help, name + '.json'), absolute))) continue
        if (instructions && !relative(join(help, 'instructions.md'), absolute) &&
            op.output?.replace(/^1 line,/, '1 lines,') ===
              `${instructions.split('\n').length} lines, ${Buffer.byteLength(instructions)} bytes`) continue
      }
      errors.push('Unexpected external file access')
    }
  }
}

function targetHit(capability, calls, operations) {
  if (!capability) return calls.some(e => e.ok)
  if (!calls.some(e => e.ok && e.hit === capability)) return false
  if (capability === 'dedup') {
    let revision
    for (const op of operations) {
      if (op.failed || op.server !== 'bench' || op.name !== 'read_slices') continue
      const header = /^policy\.py L2-L13 \[rev:([a-f0-9]+), \d+L\]( Unchanged)?\r?$/m.exec(op.output)
      if (!header) continue
      if (!header[2]) revision = header[1]
      else if (header[1] === revision) return true
    }
    return false
  }
  // A valid action can return an unrelated map, an empty result or a partial pack.
  const markers = {
    task_context: ['src/inventory.ts:1', 'src/cart.ts:2', 'src/retry.ts:2', 'tests/cart.test.ts:2'],
    pack_context: ['src/order.ts [seed,', 'src/fee.ts [dep hop:1,', 'src/config.ts [dep hop:2,'],
    semantic_refs: ['[semantic]', 'src/cart.ts:2:', 'src/fee.ts:2:'],
  }
  return operations.some(op => op.server === 'bench' && !op.failed && op.action === capability &&
    markers[capability].every(marker => op.output?.includes(marker)))
}

function repeatedRead(operations, task, cwd) {
  const policy = task.files['policy.py'].trimEnd().split('\n').slice(1).map(s => s.trim())
  const reads = operations.filter(op => {
    if (op.failed) return false
    if (op.name === 'read_file') {
      const { Path, StartLine, EndLine } = op.parameters
      return Path && !relative(join(cwd, 'policy.py'), resolve(cwd, Path)) && StartLine === 2 && EndLine === 13 &&
        /^\d+ lines?, \d+ bytes?$/.test(op.output)
    }
    if (!['read_slices', 'command_execution'].includes(op.name)) return false
    const lines = (op.output ?? '').trim().split('\n').map(sourceLine)
    if (op.name === 'read_slices' && /^policy\.py L2-L13 /.test(lines[0])) lines.shift()
    return isDeepStrictEqual(lines, policy)
  })
  return reads.length >= 2
}

export function score(initial, outcome, events, evidence, model, errors = []) {
  const { host, group, round, cwd, promptHash, source } = initial
  const { surface } = initial
  const task = (surface ? studyTasks : tasks).find(t => t.id === initial.task)
  const expected = initial.repository?.source ?? Object.fromEntries(Object.entries(task.files).map(([path, text]) => [path, hash(text)]))
  if (!isDeepStrictEqual(source, expected)) errors.push('Fixture mismatch')
  const before = { ...initial.before }
  if (host === 'agy' && group !== 'native' && !initial.plugins) {
    if (!before['.agents/mcp_config.json']) errors.push('Missing workspace MCP registration')
    delete before['.agents/mcp_config.json']
  }
  if (!isDeepStrictEqual(before, expected)) errors.push('Unexpected initial workspace')
  const service = initial.plugins ? (host === 'agy' ? 'agyrs_agyrs' : 'agyrs') : 'bench'
  const { operations, answer, completed, ...stats } = parseEvents(events, { host, model, cwd, task, service })
  const calls = checkEvidence(group, evidence, operations, errors, surface, service)
  const instructions = evidence.find(e => e.kind === 'list')?.instructions
  const verifiedHelp = initial.sha256 && typeof instructions === 'string' && hash(instructions) === outcome.instructionsHash
  checkScope(initial, operations, errors, verifiedHelp ? instructions : undefined)
  // A terminal CLI deadline with matched identity and measured usage is a failed attempt.
  // A killed process, missing result or mismatched session still invalidates the comparison.
  const deadline = surface && stats.printTimeout && outcome.code === 3 && stats.usage
  if (!stats.session || (!deadline && (!completed || outcome.code !== 0)) || outcome.timedOut) errors.push('Incomplete host run')
  const exposed = targetHit(task.capability, calls, operations)
  const passed = task.repo ? verifyRepositoryTask(task, initial.repository, initial.before, outcome.after, answer)
    : (surface ? task.allowed.length : task.id === 'eta') ? outcome.editPassed === true : task.check(cwd, answer)
  const repeat = task.capability === 'dedup' ? exposed || repeatedRead(operations, task, cwd) : null
  const ok = completed && passed && repeat !== false && outcome.inScope === true && !stats.denied && !errors.length
  return {
    host, task: task.id, group, round, promptHash, ...stats, elapsedMs: outcome.elapsedMs,
    ...(surface && { approvalBlocks: (host === 'agy' ? stats.denied : operations.filter(op => op.approvalBlocked).length)
      + calls.filter(call => call.approvalBlocked).length,
      schemaBytes: evidence.find(e => e.kind === 'list')?.schemaBytes ?? 0,
      instructionsBytes: Buffer.byteLength(instructions ?? '') }),
    valid: !errors.length, errors, ok, passed, repeat, inScope: outcome.inScope, exposed, bench: calls,
  }
}

export function report(out) {
  const plan = read(join(out, 'plan.json'))
  if (plan.baseline && (plan.sha256 === plan.baseline.sha256 ||
      [plan, plan.baseline].some(binary => !binary.build || !isAbsolute(binary.exe) || !/^[a-f0-9]{64}$/.test(binary.sha256)))) {
    throw new Error('Expected two distinct comparison binaries')
  }
  if (plan.agyEager !== undefined && (!plan.baseline || !Array.isArray(plan.agyEager) ||
      !plan.agyEager.length || plan.agyEager.some(name => !tools.includes(name)) ||
      !isDeepStrictEqual(plan.agyEager, [...new Set(plan.agyEager)].sort()))) {
    throw new Error('Invalid Antigravity eager tool list')
  }
  const inputs = join(out, 'inputs.json')
  const changed = existsSync(inputs) ? read(inputs).changed : null
  const checks = []
  if (plan.build && !changed) checks.push('Run has not finished checking inputs')
  if (changed?.length) checks.push('Inputs changed during execution: ' + changed.join(', '))
  const continuations = []
  for (let i = 1; existsSync(join(out, 'resume-' + i + '.json')); i++) {
    const path = join(out, 'resume-' + i + '-inputs.json')
    continuations.push(read(join(out, 'resume-' + i + '.json')))
    if (!existsSync(path) || !isDeepStrictEqual(read(path).changed, [])) checks.push('Unverified continuation ' + i)
  }
  if (plan.sources['fixtures.mjs'] !== hash(readFileSync(new URL('fixtures.mjs', import.meta.url)))) {
    checks.push('Scoring fixture changed since collection')
  }
  if (plan.surface && plan.sources['surface-tasks.mjs'] !== hash(readFileSync(new URL('surface-tasks.mjs', import.meta.url)))) {
    checks.push('Surface fixtures changed since collection')
  }
  const selected = plan.repositories ? studyTasks : plan.surface ? surfaceTasks : tasks
  const selectedGroups = plan.plugins ? pluginGroups : plan.repositories ? repoGroups : undefined
  if (plan.repositories) {
    for (const name of repoModules) {
      const file = name + '.mjs'
      if (plan.sources[file] !== hash(readFileSync(new URL(file, import.meta.url)))) checks.push('Changed fixture ' + file)
    }
  }
  const rows = []
  const sessions = new Set()
  const prompts = new Map()
  for (const [host, model] of Object.entries(plan.models)) {
    for (const [i, pair] of plan.order.entries()) {
      const state = join(out, host + '-' + i)
      if (!existsSync(join(state, 'outcome.json'))) continue
      const initial = read(join(state, 'initial.json'))
      const errors = [...checks]
      if (host !== initial.host || Object.keys(pair).some(k => pair[k] !== initial[k])) {
        throw new Error('Trial does not match plan: ' + state)
      }
      const id = host + '/' + pair.task
      const fixture = selected.find(t => t.id === pair.task)
      const surface = plan.surface && { ...plan.surface[host][pair.group], allowed: fixture.allowed }
      if (plan.baseline || surface) {
        const binary = pair.group === 'baseline' ? plan.baseline : plan
        if (initial.exe !== binary.exe || initial.sha256 !== binary.sha256) {
          throw new Error('Mismatched comparison binary: ' + state)
        }
        if (initial.promptHash !== hash(promptFor(host, fixture, true, surface, plan.plugins))) {
          throw new Error('Expected unguided comparison prompt: ' + state)
        }
      }
      if (!initial.promptHash || (prompts.has(id) && prompts.get(id) !== initial.promptHash)) {
        throw new Error('Missing or mismatched prompt hash: ' + id)
      }
      prompts.set(id, initial.promptHash)
      const path = join(state, 'evidence.jsonl')
      const events = lines(join(state, 'events.jsonl'), errors)
      // Antigravity 1.6.4 omits eager MCP tools from init.tools. Check the
      // registration independently of which tools the model chose to call.
      if (plan.plugins && pair.group === 'native' && initial.pluginServer !== null) {
        throw new Error('Unexpected native plugin registration: ' + state)
      }
      if ((host === 'agy' || plan.plugins) && (plan.baseline || surface) && pair.group !== 'native') {
        const config = registration({
          ...initial, surface, comparison: true, agyEager: surface?.eager ?? plan.agyEager,
          state: join(plan.collectionDir ?? out, host + '-' + i),
        }, plan.runtime)
        if (plan.plugins ? !isDeepStrictEqual(initial.pluginServer, config.mcpServers.bench) :
            initial.before['.agents/mcp_config.json'] !== hash(JSON.stringify(config))) {
          throw new Error('Mismatched ' + (host === 'agy' ? 'Antigravity' : 'Codex') + ' registration: ' + state)
        }
      }
      const evidence = existsSync(path) ? lines(path, errors) : []
      if (plan.baseline && evidence.some(e => e.kind === 'list' &&
          (typeof e.instructions !== 'string' || !e.instructions.trim()))) {
        errors.push('Missing comparison server instructions')
      }
      const row = score({ ...initial, surface, plugins: plan.plugins, repository: plan.repositories?.[fixture.repo], profile: plan.profile }, read(join(state, 'outcome.json')),
        events, evidence, model, errors)
      if (plan.plugins) row.plugin = pluginActivity(state, initial.cwd, evidence)
      if (row.session && sessions.has(row.session)) throw new Error('Reused host session: ' + state)
      sessions.add(row.session)
      rows.push(row)
    }
  }
  const result = plan.surface ? summarizeSurface(rows, plan.rounds, selected.map(t => t.id), selectedGroups, plan.models)
    : summarize(rows, plan.rounds, plan)
  const complete = result.complete ?? Object.values(result.hosts).every(host => host.comparison
    ? host.comparison.complete
    : (plan.example || host.natural.complete) && Object.values(host.ablations).every(test => test.complete))
  const scoring = Object.fromEntries(['events', 'fixtures', 'hosts', 'report', 'trace', 'surface', 'surface-tasks',
    ...(plan.plugins ? ['plugins'] : []), ...(plan.repositories ? repoModules : [])].map(name => {
    const file = name + '.mjs'
    return [file, hash(readFileSync(new URL(file, import.meta.url)))]
  }))
  writeFileSync(join(out, 'report.json'), JSON.stringify({ complete, plan, continuations, scoring, ...result, rows }, null, 2) + '\n')
  console.log({ attempts: rows.length, successes: rows.filter(row => row.ok).length, complete })
  if (!complete) process.exitCode = 1
}
