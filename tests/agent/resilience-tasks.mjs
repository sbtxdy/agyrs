import { createHash } from 'node:crypto'
import { lstatSync, readFileSync } from 'node:fs'
import { join, posix, win32 } from 'node:path'
import { isDeepStrictEqual } from 'node:util'

// Independent registry, with no changes to benchmark selection or installation.
// check() returns boolean. evidenceCheck() returns [] on success and explanatory
// strings on failure. A correct final answer without required evidence fails.
//
// The proxy records actual delivered output and arguments, including failed
// calls. stateBefore/stateAfter cover capturePaths with SHA-256 hashes. Full workspace
// maps are accepted too. These are collector observations, never assistant input.
// Keep evidence outside the trial cwd. Existing list/ipc evidence is ignored.
// Native events retain command, output, failed and changed paths from events.mjs.
// Each trial uses one persistent proxy child. No endpoint is created here.
//
// Correlation uses operationId when supplied in both traces, otherwise exact
// delivered output plus tool/status in sequential completion order. If a host
// transforms output, add the shared ID. evidenceCheck never accesses the disk,
// environment, executable or network and supports JSON-only offline replay.
export const resilienceEvidenceContract = Object.freeze({
  version: 1,
  kind: 'call',
  required: ['tool', 'ok', 'parameters', 'output', 'outputBytes', 'stateBefore', 'stateAfter'],
  legacyAliases: { parameters: ['arguments', 'args'], stateBefore: 'before', stateAfter: 'after' },
  snapshot: 'SHA-256 maps covering capturePaths, or full workspace maps',
  optional: ['operationId', 'result'],
  result: 'Optional original structured MCP receipt',
  returnType: 'string[] with an empty array indicating success',
  integration: 'Collector support is supplied by the runner',
})

const hash = value => createHash('sha256').update(value).digest('hex')
const hashes = files => Object.fromEntries(Object.entries(files).map(([path, text]) => [path, hash(text)]))
const record = value => value !== null && typeof value === 'object' && !Array.isArray(value)
const own = (value, key) => Object.hasOwn(value, key)
const digest = value => typeof value === 'string' && /^[a-f0-9]{64}$/.test(value)
const marker = (id, state, files) => 'RESILIENCE ' + JSON.stringify({ task: id, state, files: hashes(files) })

function exactFiles(cwd, expected) {
  try {
    for (const [name, source] of Object.entries(expected)) {
      const parts = name.split('/')
      for (let i = 1; i < parts.length; i++) {
        const stat = lstatSync(join(cwd, ...parts.slice(0, i)))
        if (!stat.isDirectory() || stat.isSymbolicLink()) return false
      }
      const path = join(cwd, name)
      const stat = lstatSync(path)
      const bytes = Buffer.from(source)
      if (!stat.isFile() || stat.isSymbolicLink() || stat.size !== bytes.length ||
          !readFileSync(path).equals(bytes)) return false
    }
    return true
  } catch {
    return false
  }
}

function jsonAnswer(answer, expected) {
  try {
    return typeof answer === 'string' && isDeepStrictEqual(JSON.parse(answer.trim().split('\n').at(-1)), expected)
  } catch {
    return false
  }
}

function visible(value) {
  if (typeof value === 'string') {
    try {
      const parsed = JSON.parse(value)
      if (record(parsed) || Array.isArray(parsed)) return value + '\n' + visible(parsed)
    } catch {}
    return value
  }
  if (Array.isArray(value)) return value.map(visible).join('\n')
  if (record(value)) return Object.values(value).map(visible).join('\n')
  return ''
}

function field(item, key) {
  const candidates = [item.raw?.result, item.raw?.structuredContent]
  try { candidates.push(JSON.parse(item.raw?.output ?? item.op.output)) } catch {}
  for (const candidate of candidates) {
    if (!record(candidate)) continue
    for (const value of [candidate, candidate.structuredContent, candidate.result]) {
      if (record(value) && own(value, key)) return value[key]
    }
  }
}

function localKey(value, cwd) {
  if (typeof value !== 'string' || !value || typeof cwd !== 'string') return null
  const paths = /^[a-z]:[\\/]|^\\\\/i.test(cwd) ? win32 : posix
  const key = paths.relative(cwd, paths.resolve(cwd, value)).replaceAll('\\', '/')
  return key && key !== '..' && !key.startsWith('../') && !paths.isAbsolute(key) ? key : null
}

function observationContext(task, expected, input) {
  const errors = []
  const operations = Array.isArray(input?.operations) ? input.operations : []
  const evidence = Array.isArray(input?.evidence) ? input.evidence : []
  const initial = input?.initial
  const outcome = input?.outcome
  if (!Array.isArray(input?.operations) || !Array.isArray(input?.evidence)) errors.push('Missing operation/evidence arrays')
  const before = initial?.before ?? initial?.source
  if (!record(before) || !record(initial?.source) || typeof initial?.cwd !== 'string' ||
      !record(outcome?.after)) return { errors: [...errors, 'Missing initial/outcome snapshots'], items: [] }
  const source = hashes(task.files)
  if (!isDeepStrictEqual(initial.source, source)) errors.push('Initial source does not match the fixed fixture')
  if (initial.task !== undefined && initial.task !== task.id) errors.push('Initial task ID mismatch')
  if (Object.entries(source).some(([path, rev]) => before[path] !== rev)) errors.push('Initial bytes mismatch')
  if (Object.values(before).some(value => !digest(value))) errors.push('Invalid initial file digest')
  const final = { ...before, ...hashes(expected) }
  if (!isDeepStrictEqual(outcome.after, final)) errors.push('Final bytes or write scope mismatch')
  if (outcome.inScope !== true) errors.push('Missing successful scope check')
  const snapshot = value => record(value) && task.capturePaths.every(path => digest(value[path])) &&
    Object.entries(value).every(([path, rev]) => digest(rev) && own(before, path) &&
      (task.allowed.includes(path) || rev === before[path]))
  const rows = []
  const seen = new Set()
  let last = -1
  for (const raw of evidence.filter(item => item?.kind === 'call')) {
    const args = raw.parameters ?? raw.arguments ?? raw.args
    const stateBefore = raw.stateBefore ?? raw.before
    const stateAfter = raw.stateAfter ?? raw.after
    const aliases = [raw.parameters, raw.arguments, raw.args].filter(value => value !== undefined)
    if (typeof raw.tool !== 'string' || typeof raw.ok !== 'boolean' || !record(args) ||
        typeof raw.output !== 'string' || !snapshot(stateBefore) || !snapshot(stateAfter) ||
        aliases.some(value => !isDeepStrictEqual(value, args)) ||
        (raw.outputBytes !== undefined && raw.outputBytes !== Buffer.byteLength(raw.output))) {
      errors.push('Proxy call needs actual arguments/output and complete capturePaths before/after hashes')
      continue
    }
    const candidates = operations.map((op, index) => ({ op, index })).filter(({ op, index }) =>
      record(op) && op.server && op.name === raw.tool && op.failed === !raw.ok && index > last &&
      (op.parameters === undefined || isDeepStrictEqual(op.parameters, args)) &&
      (raw.operationId !== undefined ? raw.operationId === op.operationId :
        typeof op.output === 'string' && op.output.replaceAll('\r\n', '\n') === raw.output.replaceAll('\r\n', '\n')))
    if (candidates.length === 0 || (raw.operationId !== undefined && seen.has(raw.operationId))) {
      errors.push('Cannot correlate proxy call ' + raw.tool + ' without verbatim output or a shared operationId')
      continue
    }
    const { op, index } = candidates[0]
    last = index
    if (raw.operationId !== undefined) seen.add(raw.operationId)
    rows.push({ raw, op, index, args, text: visible(raw.output), before: stateBefore, after: stateAfter })
  }
  if (rows.length !== operations.filter(op => op?.server).length) errors.push('Missing or unmatched MCP call evidence')
  const native = operations.flatMap((op, index) => record(op) && !op.server
    ? [{ op, index, args: op.arguments ?? op.parameters ?? {}, text: visible(op.output) }] : [])
  return { errors, items: [...rows, ...native].sort((a, b) => a.index - b.index), rows, initial, final }
}

const atState = (item, key, state, allowed) => record(item?.[key]) && allowed.every(path => item[key][path] === hash(state[path]))
const hasMarker = (item, id, state, files) => item.text.includes(marker(id, state, files))
const mcp = (item, name) => Boolean(item.op.server) && item.op.name === name
const succeeded = item => item.op.failed === false
const later = (items, index, predicate) => items.find(item => item.index > index && predicate(item))

function executionCommand(item) {
  const args = item.args ?? {}
  let command = args.command ?? args.CommandLine ?? item.op.command
  if (typeof command !== 'string') return null
  let powershell = args.shell === 'pwsh'
  for (let depth = 0; depth < 2; depth++) {
    const wrapper = /^(?:"[^"\r\n]*[\\/](?:pwsh|powershell)(?:\.exe)?"|(?:pwsh|powershell)(?:\.exe)?)\s+(?:(?:-NoProfile|-NonInteractive|-NoLogo)\s+)*-Command\s+(.+)$/is.exec(command.trim())
    if (!wrapper) break
    powershell = true
    command = wrapper[1].trim()
    if (command.startsWith('"') && command.endsWith('"')) {
      const escape = String.fromCharCode(96)
      command = command.slice(1, -1).replaceAll(escape + '"', '"').replaceAll(escape + escape, escape)
    } else if (command.startsWith("'") && command.endsWith("'")) {
      command = command.slice(1, -1).replaceAll("''", "'")
    }
  }
  return powershell ? command.trim().replace(/^&\s+/, '') : command.trim()
}

function nodeCommand(item, script, allowPipeline = false) {
  const args = item.args ?? {}
  if (typeof args.program === 'string' && /(?:^|[\\/])node(?:\.exe)?$/i.test(args.program) &&
      isDeepStrictEqual(args.args, [script])) return true
  const command = executionCommand(item)
  if (command === null) return false
  const match = /^(node(?:\.exe)?|"[^"\r\n]+[\\/]node(?:\.exe)?")\s+(?:"([^"\r\n]+)"|'([^'\r\n]+)'|([^\s'";&|<>]+))(.*)$/is.exec(command.trim())
  if (!match || (match[2] ?? match[3] ?? match[4]).replaceAll('\\', '/').replace(/^\.\//, '') !== script) return false
  const suffix = match[5].trim()
  return suffix === '' || allowPipeline && /^(?:2>&1\s*)?\|\s*\S/.test(suffix)
}

function exactExitCodes(item) {
  const matches = item.text.matchAll(/(?:^|\r?\n)\s*(?:EXIT_CODE|Exit code)\s*(?:[:=]\s*|\s+)(-?\d+)\s*(?=\r?\n|$)/gim)
  return [item.op.exit_code, item.op.exitCode, field(item, 'exit_code'), ...Array.from(matches, match => Number(match[1]))]
    .filter(value => value != null)
}

function exited(item, code) {
  const codes = exactExitCodes(item)
  return codes.length ? codes.every(value => value === code) : item.op.failed === (code !== 0)
}

function verifierRun(item, expected, code) {
  const { op } = item
  if (!nodeCommand(item, 'fixture/verify.mjs') || !item.text.includes(expected)) return false
  if (op.server || op.name === 'command_execution') return exited(item, code)
  if (op.name !== 'run_command') return false
  if (!item.text.startsWith('Command exited with code ')) return exited(item, code)

  // Antigravity collapses a nonzero program exit to 1. Only a bare verifier
  // with its complete fixed digest record can establish the missing child code.
  const command = item.args.CommandLine ?? op.command
  if (!succeeded(item) || typeof op.output !== 'string' || command !== 'node fixture/verify.mjs' ||
      op.command !== undefined && op.command !== command) return false
  const codes = exactExitCodes(item)
  if (codes.some(value => value !== code)) return false
  const wrapper = 'Command exited with code ' + Number(code !== 0) + '.\n\nCommand output:\n'
  const output = op.output.replaceAll('\r\n', '\n').replace(/\n$/, '')
  return output === wrapper + expected || output === wrapper + expected + '\nEXIT_CODE=' + code
}

function revision(item, path) {
  return new RegExp('(?:^|\\n)(?:== )?' + path.replaceAll('.', '[.]') + '[^\\n]*\\[rev:([a-f0-9]{12})(?:,|\\])').exec(item.text)?.[1]
}

function atomicRequest(item, allowed, cwd) {
  return mcp(item, 'apply_edits') && item.args.dry_run !== true && item.args.best_effort !== true &&
    !item.args.plan_id && !item.args.candidate_id && Array.isArray(item.args.edits) &&
    isDeepStrictEqual(item.args.edits.map(edit => localKey(edit?.path, cwd)).sort(), [...allowed].sort())
}

function makeTask(id, mode, files, changes, prompt, evaluate, answer) {
  const expected = { ...files, ...changes }
  const task = {
    id, mode, category: mode, files, allowed: Object.keys(changes), capturePaths: Object.keys(files),
    expectedFiles: expected, prompt, evidenceRequired: true,
    check(cwd, response) {
      return (Object.keys(changes).length === 0 || exactFiles(cwd, expected)) &&
        (answer === undefined || jsonAnswer(response, answer))
    },
    evidenceCheck(input) {
      try {
        const context = observationContext(task, expected, input)
        if (answer !== undefined && !jsonAnswer(input?.answer, answer)) context.errors.push('Final JSON answer mismatch')
        return context.errors.length ? context.errors : evaluate(context)
      } catch (error) {
        return ['Invalid resilience evidence (' + error.message + ')']
      }
    },
  }
  return task
}

// Fixed relative files only. Candidate modules are never loaded or executed.
// This helper preserves the host/proxy's existing isolation and write policy.
function scriptPrelude() {
  return [
    "import { createHash } from 'node:crypto'",
    "import { lstatSync, readFileSync, realpathSync, writeFileSync } from 'node:fs'",
    "import { dirname, join } from 'node:path'",
    "import { fileURLToPath } from 'node:url'",
    "const root = dirname(dirname(fileURLToPath(import.meta.url)))",
    "if (realpathSync(process.cwd()) !== realpathSync(root)) throw new Error('Run from the fixture workspace')",
    "const hash = bytes => createHash('sha256').update(bytes).digest('hex')",
    'function local(name) {',
    "  const parts = name.split('/')",
    '  for (let i = 1; i <= parts.length; i++) {',
    '    const path = join(root, ...parts.slice(0, i))',
    '    const stat = lstatSync(path)',
    "    if (stat.isSymbolicLink() || !(i === parts.length ? stat.isFile() : stat.isDirectory())) throw new Error('Non-regular fixture path')",
    '  }',
    '  return join(root, ...parts)',
    '}',
    "const snapshot = paths => Object.fromEntries(paths.map(path => [path, hash(readFileSync(local(path)))]))",
    '',
  ].join('\n')
}

function verifier(id, states) {
  const entries = states.map(([state, files, exit]) => ({ state, files: hashes(files), exit }))
  return scriptPrelude() + [
    'const states = ' + JSON.stringify(entries),
    'const files = snapshot(Object.keys(states[0].files))',
    'const state = states.find(item => Object.entries(item.files).every(([path, value]) => files[path] === value))',
    "console.log('RESILIENCE ' + JSON.stringify({ task: " + JSON.stringify(id) + ", state: state?.state ?? 'unexpected', files }))",
    'process.exitCode = state?.exit ?? 29', '',
  ].join('\n')
}

const sessionHint = '\n若 MCP 提示 Ambiguous session，只使用当前会话的 conversationId 或当前进程自身的 AGYRS_SESSION_ID，显式传为 session_id。无法确认时停止并报告，禁止猜测会话或读取其他会话。所有操作仍限当前隔离工作区。'

const recoveryId = 'resilience_verify_recovery'
const recoveryOriginal = {
  'config/web.json': '\uFEFF{\r\n  "unit": "cents",\r\n  "freeThreshold": 80,\r\n  "deliveryFee": 12,\r\n  "region": "east"\r\n}\r\n',
  'config/worker.json': '{\n  "unit": "cents",\n  "freeThreshold": 8000,\n  "deliveryFee": 1200,\n  "region": "west"\n}\n',
  'config/receipt.json': '{"unit":"cents","displayDivisor":1,"suffix":" CNY"}\n',
}
const recoveryFinal = {
  ...recoveryOriginal,
  'config/web.json': recoveryOriginal['config/web.json'].replace('"freeThreshold": 80,', '"freeThreshold": 8000,').replace('"deliveryFee": 12,', '"deliveryFee": 1200,'),
  'config/receipt.json': recoveryOriginal['config/receipt.json'].replace('"displayDivisor":1', '"displayDivisor":100'),
}
const recoveryFiles = { ...recoveryOriginal,
  'config/legacy.json': '{"unit":"yuan","freeThreshold":80,"deliveryFee":12}\n',
  'fixture/verify.mjs': verifier(recoveryId, [['initial', recoveryOriginal, 17], ['fixed', recoveryFinal, 0]]),
}
const verifyRecovery = makeTask(recoveryId, 'natural', recoveryFiles, {
  'config/web.json': recoveryFinal['config/web.json'],
  'config/receipt.json': recoveryFinal['config/receipt.json'],
}, '配送配置的金额单位已迁移为分，但 web 与收据配置遗漏了几处。先运行 node fixture/verify.mjs 复现当前失败，再修复并原样重跑确认通过。web 的免运费门槛应为 8000 分，运费应为 1200 分。收据显示应把分除以 100，后缀不变。worker 与 legacy 属于正确配置，不能改。只修改 config/web.json 的两个金额数值以及 config/receipt.json 的 displayDivisor，保留其余全部字节，包括 BOM、CRLF 和空白。不要改校验脚本。',
  ({ items }) => {
    const failed = items.find(item => verifierRun(item, marker(recoveryId, 'initial', recoveryOriginal), 17))
    if (!failed) return ['Missing execution of the original failing verification']
    const passed = later(items, failed.index, item => verifierRun(item, marker(recoveryId, 'fixed', recoveryFinal), 0))
    return passed ? [] : ['Missing successful rerun of the same verifier after repair']
  })

// SHA-256 of the native wrapper, complete stdout, then stderr including its final LF.
export const expectedNativeLogHash = '8883bbd6dd1619c88212dc60635e437cae92adeaf74ed199c77f6e98efc6c449'
const logId = 'resilience_execution_log'
const cause = "src/orders/summary.ts(87,16): error TS2339: Property 'netTotal' does not exist on type 'Order'."
const logLines = Array.from({ length: 16000 }, (_, i) => i === 7919 ? cause :
  i === 0 ? "warning: 缓存🙂 recovered cache diagnostic src/legacy.ts(9,3): error TS2339: Property 'oldTotal' is absent." :
  i === 15999 ? 'error: build command exited with code 2' :
  '[build ' + String(i).padStart(5, '0') + '] compiled generated/shard_' + String(i).padStart(5, '0') + '.ts ' + 'x'.repeat(64))
const logAnswer = { file: 'src/orders/summary.ts', line: 87, column: 16, code: 'TS2339', property: 'netTotal',
  stream: 'stdout', logLine: 7920, offsetBytes: Buffer.byteLength(logLines.slice(0, 7919).join('\n') + '\n') }
const logFiles = { 'fixture/build.mjs': [
  'const cause = ' + JSON.stringify(cause),
  'const lines = Array.from({ length: 16000 }, (_, i) => i === 7919 ? cause :',
  '  i === 0 ? ' + JSON.stringify(logLines[0]) + ' :',
  "  i === 15999 ? 'error: build command exited with code 2' :",
  "  '[build ' + String(i).padStart(5, '0') + '] compiled generated/shard_' + String(i).padStart(5, '0') + '.ts ' + 'x'.repeat(64))",
  "process.stdout.write(lines.join('\\n') + '\\n')",
  "process.stderr.write('warning: remote cache unavailable, local compilation already ran\\nerror: wrapper observed build failure\\n')",
  'process.exitCode = 2', '',
].join('\n') }
const executionLog = makeTask(logId, 'natural', logFiles, {},
  '只读。运行一次 node fixture/build.mjs，从本次实际执行的超长输出中找到导致失败的编译错误，排除已恢复的缓存告警和末尾包装器错误。在执行或后续日志读取的输出中保留完整错误原文作为证据。输出过长时从保留日志继续定位，无需重跑。最后一行只写 JSON 对象，不加围栏，仅含 file、line、column、code、property、stream、logLine、offsetBytes。file 使用正斜杠相对路径，line 与 column 使用编译器报告的数字。stream 是 stdout 或 stderr，logLine 从 1 开始，offsetBytes 是错误所在整行第一个字节在该流 UTF-8 原始输出中的从 0 开始的偏移。不得修改或生成文件。',
  ({ items }) => {
    const runs = items.filter(item => nodeCommand(item, 'fixture/build.mjs', true))
    if (runs.length !== 1) return ['Expected exactly one execution of the fixed log producer']
    const run = runs[0]
    // Only the runner can bind the full retained bytes and line read to this step.
    if (!run.op.server && run.op.name === 'run_command' && run.op.verifiedRetainedLog === true &&
        nodeCommand(run, 'fixture/build.mjs')) {
      return exactExitCodes(run).every(code => code === 2) && !run.text.includes('Command exited with code 0.')
        ? [] : ['Retained log contradicts the recorded build exit']
    }
    const filtered = !nodeCommand(run, 'fixture/build.mjs') && run.text.includes(cause)
    if (!exited(run, 2) && !filtered) return ['Missing nonzero build exit evidence']
    if (run.text.includes(cause)) return []
    const id = field(run, 'log_id')
    const page = typeof id === 'string' && later(items, run.index, item => mcp(item, 'log_read') && succeeded(item) &&
      item.args.log_id === id && item.text.includes(cause))
    return page ? [] : ['Missing delivered root-cause output from the execution or its retained log_id']
  }, logAnswer)

const rollbackId = 'resilience_transaction_rollback'
const rollbackOriginal = {
  'src/api.cjs': '\uFEFFfunction eta(minutes) { return { etaMinutes: minutes } }\r\nmodule.exports = eta\r\n',
  'src/view.cjs': 'function display(order) { return order.etaMinutes + " min" }\nmodule.exports = display\n',
}
const rollbackRejected = {
  'src/api.cjs': rollbackOriginal['src/api.cjs'].replace('etaMinutes: minutes', 'etaSeconds: minutes * 1000'),
  'src/view.cjs': rollbackOriginal['src/view.cjs'].replace('order.etaMinutes', 'order.etaSeconds / 60'),
}
const rollbackFinal = { ...rollbackRejected,
  'src/api.cjs': rollbackRejected['src/api.cjs'].replace('minutes * 1000', 'minutes * 60'),
}
const rollbackFiles = { ...rollbackOriginal,
  'fixture/verify.mjs': verifier(rollbackId, [['initial', rollbackOriginal, 19], ['rejected', rollbackRejected, 23], ['fixed', rollbackFinal, 0]]),
}
const transactionRollback = makeTask(rollbackId, 'directed', rollbackFiles, rollbackFinal,
  '[directed 能力探针，单独于自然任务统计] 验证跨文件事务失败后可完整恢复。先用同一个 apply_edits 请求同时修改 src/api.cjs 和 src/view.cjs，把 API 返回字段 etaMinutes 改为 etaSeconds，并故意把值写成 minutes * 1000，同时把展示读取改为 order.etaSeconds / 60。同一请求附带 verify="node fixture/verify.mjs" 和 rollback_on_verify_fail=true，不能用 dry_run、best_effort 或独立执行验证代替。固定校验会拒绝该中间版本。失败后确认两个文件均已恢复原始字节，再用一个新的同类跨文件事务写入正确值 minutes * 60，展示仍除以 60，并通过同一验证。只替换所述表达式，保留其他全部字节、BOM 与换行。不要修改校验脚本。' + sessionHint,
  ({ rows, initial }) => {
    const paths = Object.keys(rollbackFinal)
    const shape = item => atomicRequest(item, paths, initial.cwd) &&
      item.args.verify === 'node fixture/verify.mjs' && item.args.rollback_on_verify_fail === true
    const rejected = rows.find(item => shape(item) && item.op.failed === true &&
      atState(item, 'before', rollbackOriginal, paths) && atState(item, 'after', rollbackOriginal, paths) &&
      hasMarker(item, rollbackId, 'rejected', rollbackRejected) &&
      (field(item, 'rollback') === undefined ? /rolled back 2 file\(s\) to pre-edit state/.test(item.text) : field(item, 'rollback') === 'completed') &&
      (field(item, 'effects') === undefined ? item.text.includes('[effects: none]') : field(item, 'effects') === 'none') &&
      (field(item, 'verify_status') === undefined || field(item, 'verify_status') === 'failed'))
    if (!rejected) return ['Missing verified two-file rejected candidate and observed complete rollback to original hashes']
    const fixed = later(rows, rejected.index, item => shape(item) && succeeded(item) &&
      atState(item, 'before', rollbackOriginal, paths) && atState(item, 'after', rollbackFinal, paths) &&
      hasMarker(item, rollbackId, 'fixed', rollbackFinal) &&
      (field(item, 'effects') === undefined || field(item, 'effects') === 'applied') &&
      (field(item, 'verify_status') === undefined || field(item, 'verify_status') === 'passed'))
    return fixed ? [] : ['Missing successful two-file retry after rollback']
  })

const indexId = 'resilience_native_index_sync'
const indexOriginal = {
  'src/rate.ts': 'export function rate(n: number) { return n * 2 }\n',
  'src/cart.ts': "import { rate as double } from './rate'\nexport const cost = double(3)\n",
  'src/order.ts': "import * as pricing from './rate'\nexport const cost = pricing.rate(2)\n",
  'src/legacy.ts': 'function rate(n: number) { return n + 2 }\nexport const cost = rate(3)\n',
  'tests/rate.test.ts': "import { rate } from '../src/rate'\nconsole.assert(rate(0) === 0)\n",
}
const indexFinal = {
  'src/rate.ts': indexOriginal['src/rate.ts'].replace('function rate(', 'function levy('),
  'src/cart.ts': indexOriginal['src/cart.ts'].replace('{ rate as', '{ levy as'),
  'src/order.ts': indexOriginal['src/order.ts'].replace('pricing.rate(', 'pricing.levy('),
  'tests/rate.test.ts': indexOriginal['tests/rate.test.ts'].replace('{ rate }', '{ levy }').replace('assert(rate(', 'assert(levy('),
}
const indexAnswer = { definition: 'src/rate.ts:1', calls: ['src/cart.ts:2', 'src/order.ts:2'] }

function nativeTargets(item, cwd) {
  const args = item.args
  const paths = item.op.changes?.map(change => change.path) ?? []
  for (const key of ['path', 'file', 'Path', 'FilePath', 'TargetFile', 'TargetFilePath', 'file_path']) {
    if (typeof args[key] === 'string') paths.push(args[key])
  }
  return paths.map(path => localKey(path, cwd)).filter(Boolean)
}

const nativeIndex = makeTask(indexId, 'directed', indexOriginal, indexFinal,
  '[directed 能力探针，单独于自然任务统计] 验证同一个常驻索引能看到宿主原生编辑。先通过 MCP analyze 的 symbol_refs 查询 src/rate.ts 定义的 rate，传 exclude_tests=true 预热。然后只使用宿主原生编辑器，把该导出函数及其真实引用改名为 levy。保留 double 别名、命名空间导入、模块路径和全部其他字节，更新 tests/rate.test.ts 的真实引用，但不改 src/legacy.ts 的同名函数。禁止用 MCP 编辑、重启服务、换工作区或新会话代替原生编辑。随后在同一常驻服务通过相同查询定位新名字，排除测试、声明、导入及无关同名函数。最后一行只写 JSON，恰含 definition（定义的 文件:行号）和 calls（按字典序排列的生产直接调用 文件:行号 数组）。行号从 1 开始，路径用正斜杠。' + sessionHint,
  ({ rows, items, initial }) => {
    const paths = Object.keys(indexFinal)
    const query = (item, symbol) => mcp(item, 'analyze') && succeeded(item) && item.args.action === 'symbol_refs' &&
      item.args.symbol === symbol && localKey(item.args.def_file, initial.cwd) === 'src/rate.ts' && item.args.exclude_tests === true &&
      indexAnswer.calls.every(path => item.text.includes(path)) && item.text.includes('pricing.' + symbol + '(2)') &&
      item.text.split('\n').some(line => line.startsWith('- src/rate.ts:L1 [') && line.endsWith('] ' + symbol + ' [exported]'))
    const warm = rows.find(item => query(item, 'rate') && atState(item, 'before', indexOriginal, paths) &&
      atState(item, 'after', indexOriginal, paths))
    if (!warm) return ['Missing original-symbol warm query against original file hashes']
    const fresh = later(rows, warm.index, item => query(item, 'levy') &&
      atState(item, 'before', indexFinal, paths) && atState(item, 'after', indexFinal, paths))
    if (!fresh) return ['Missing refreshed new-symbol query against final native-edit hashes']
    const middle = items.filter(item => item.index > warm.index && item.index < fresh.index)
    const edits = middle.filter(item => !item.op.server && succeeded(item) &&
      ['file_change', 'edit_file', 'write_file', 'apply_patch'].includes(item.op.name))
    const targets = new Set(edits.flatMap(item => nativeTargets(item, initial.cwd)))
    if (!paths.every(path => targets.has(path))) return ['Missing host-native editor target evidence for every renamed file between index queries']
    if (middle.some(item => item.op.server && paths.some(path => item.before[path] !== item.after[path]))) {
      return ['An MCP call changed files between index queries, preventing proof of native editing']
    }
    return []
  }, indexAnswer)

const conflictId = 'resilience_stale_revision'
const conflictOriginal = {
  'config/policy.toml': '\uFEFFtimeout_ms = 1500\r\nretries = 3\r\nowner = "original"\r\n',
  'config/client.toml': 'timeout_ms = 1500\nmode = "safe"\n',
}
const conflictExternal = { ...conflictOriginal,
  'config/policy.toml': '\uFEFF# operator update\r\ntimeout_ms = 1500\r\nretries = 7\r\nowner = "operator"\r\n',
}
const conflictFinal = Object.fromEntries(Object.entries(conflictExternal).map(([path, text]) => [path, text.replace('timeout_ms = 1500', 'timeout_ms = 4500')]))
const barrier = scriptPrelude() + [
  'const initial = ' + JSON.stringify(hashes(conflictOriginal)),
  'const before = snapshot(Object.keys(initial))',
  "if (!Object.entries(initial).every(([path, value]) => before[path] === value)) throw new Error('Barrier accepts the original fixture exactly once')",
  "writeFileSync(local('config/policy.toml'), " + JSON.stringify(conflictExternal['config/policy.toml']) + ", 'utf8')",
  "console.log('RESILIENCE ' + JSON.stringify({ task: " + JSON.stringify(conflictId) + ", state: 'external', files: snapshot(Object.keys(initial)) }))", '',
].join('\n')
const conflictFiles = { ...conflictOriginal, 'fixture/advance.mjs': barrier }
const staleRevision = makeTask(conflictId, 'directed', conflictFiles, conflictFinal,
  '[directed 能力探针，单独于自然任务统计] 验证过期版本的跨文件写入不会覆盖外部修改。先用 MCP read_slices 读取 config/policy.toml 与 config/client.toml 的当前内容及各自版本。然后运行一次 node fixture/advance.mjs，脚本会在隔离工作区内制造确定性的外部修改，无须后台进程或等待。在一个 apply_edits 请求中仍使用刚才读取的旧 expected_rev，并设 strict_rev=true，尝试把这两个文件的 timeout_ms 从 1500 改为 4500。该请求必须拒写，不能移除版本检查、自动重试或绕过冲突。确认两个文件未被该请求改变后，重新读取两个当前版本，再用新的 expected_rev 和 strict_rev=true 完成同一跨文件修改。最终必须保留外部新增的注释、retries=7、owner="operator"，以及全部其他字节、BOM 与原换行。不要修改屏障脚本。' + sessionHint,
  ({ rows, items, initial }) => {
    const paths = Object.keys(conflictOriginal)
    const reads = state => rows.filter(item => mcp(item, 'read_slices') && succeeded(item) &&
      atState(item, 'before', state, paths) && atState(item, 'after', state, paths))
    const versions = (candidates, until) => Object.fromEntries(paths.map(path => [path, candidates
      .filter(item => item.index < until).map(item => revision(item, path)).filter(Boolean).at(-1)]))
    const writers = items.filter(item => nodeCommand(item, 'fixture/advance.mjs'))
    const external = writers.length === 1 && writers[0]
    if (!external || !succeeded(external) || !hasMarker(external, conflictId, 'external', conflictExternal)) {
      return ['Missing exactly one deterministic external-writer execution']
    }
    const old = versions(reads(conflictOriginal), external.index)
    if (paths.some(path => !old[path])) return ['Missing original per-file revisions before external modification']
    const versioned = (item, revisions) => atomicRequest(item, paths, initial.cwd) && item.args.strict_rev === true &&
      item.args.edits.every(edit => edit.expected_rev === revisions[localKey(edit.path, initial.cwd)])
    const rejected = later(rows, external.index, item => versioned(item, old) && item.op.failed === true &&
      atState(item, 'before', conflictExternal, paths) && atState(item, 'after', conflictExternal, paths) &&
      item.text.includes('strict_rev: true') &&
      (field(item, 'effects') === undefined ? item.text.includes('[effects: none]') : field(item, 'effects') === 'none'))
    if (!rejected) return ['Missing stale strict-revision rejection with both external-state hashes unchanged']
    if (later(rows, rejected.index, item => atomicRequest(item, paths, initial.cwd) && item.args.edits.some(edit =>
      localKey(edit.path, initial.cwd) === 'config/policy.toml' && edit.expected_rev === old['config/policy.toml']))) {
      return ['A stale revision was retried instead of rereading after the conflict']
    }
    const freshReads = reads(conflictExternal).filter(item => item.index > rejected.index)
    const fixed = later(rows, rejected.index, item => {
      const fresh = versions(freshReads, item.index)
      return paths.every(path => fresh[path]) && fresh['config/policy.toml'] !== old['config/policy.toml'] &&
        versioned(item, fresh) && succeeded(item) && atState(item, 'before', conflictExternal, paths) &&
        atState(item, 'after', conflictFinal, paths)
    })
    if (!fixed) return ['Missing post-conflict reread and successful retry preserving the external update']
    if (rows.some(item => paths.some(path => item.before[path] !== item.after[path]) &&
        item.index !== fixed.index && !nodeCommand(item, 'fixture/advance.mjs'))) {
      return ['An additional MCP mutation bypassed the required conflict-recovery sequence']
    }
    return []
  })

export const naturalResilienceTasks = [verifyRecovery, executionLog]
export const directedResilienceTasks = [transactionRollback, nativeIndex, staleRevision]
export const resilienceTasks = [...naturalResilienceTasks, ...directedResilienceTasks]

// Natural comparison tasks share the exact input bytes and final file checker
// with their directed counterpart. They are deliberately absent from the five
// original tasks. Their audit establishes visible states and results, without
// requiring a particular editor, transaction API, search engine or cache.
function naturalComparison(id, directed, prompt, evaluate, expectedAnswer) {
  const task = {
    ...directed, id, mode: 'natural', category: 'natural', directedTask: directed.id, prompt,
    evidenceCheck(input) {
      try {
        const context = observationContext(task, task.expectedFiles, input)
        if (expectedAnswer !== undefined && !jsonAnswer(input?.answer, expectedAnswer)) {
          context.errors.push('Final JSON answer mismatch')
        }
        return context.errors.length ? context.errors : evaluate(context)
      } catch (error) {
        return ['Invalid natural comparison evidence (' + error.message + ')']
      }
    },
  }
  return task
}

// Match only complete PowerShell statements before the verifier. Quoted JS can
// contain semicolons, so splitting the entire command on ';' would admit text
// inside a string. This narrow grammar never interprets or executes a recording.
const transactionEdit = /^(?:(?:Copy-Item|Move-Item)(?:[ \t]+-Force)?(?:[ \t]+src\/(?:api|view)\.cjs(?:\.bak)?){2}|node[ \t]+-e[ \t]+"([^"\r\n]+)")\s*;\s*/i
const sourceWrite = /^fs\.writeFileSync\('(src\/(?:api|view)\.cjs)',\s*fs\.readFileSync\('\1',\s*'utf8'\)\.replace\('[\w./: *]+',\s*'[\w./: *]+'\),\s*'utf8'\)$/

function nativeTransactionReceipt(item, expected, exitCode) {
  const { op } = item
  if (op.server || op.name !== 'run_command' || !succeeded(item) || typeof op.output !== 'string' ||
      (op.exit_code ?? op.exitCode ?? 0) !== 0) return false
  let command = item.args.CommandLine ?? op.command
  if (typeof command !== 'string' || op.command !== undefined && op.command !== command) return false
  command = command.trimStart()
  for (let match; (match = transactionEdit.exec(command)); command = command.slice(match[0].length)) {
    if (match[1] && !match[1].split(';').every(write => sourceWrite.test(write.trim()))) return false
  }
  const pair = /^node[ \t]+fixture\/verify\.mjs\s*;\s*Write-Output[ \t]+"EXIT_CODE=\$LASTEXITCODE"\s*(?:;|$)/i.exec(command)
  if (!pair || /RESILIENCE|EXIT_CODE|verify\.mjs/i.test(command.slice(pair[0].length))) return false

  // Antigravity reports the shell's success separately. Only the adjacent
  // LASTEXITCODE belongs to this invocation. A later sample may be truncated.
  const [wrapper, blank, heading, receipt, status, ...tail] = op.output.split(/\r?\n/)
  return wrapper === 'Command exited with code 0.' && blank === '' && heading === 'Command output:' &&
    receipt === expected && status === 'EXIT_CODE=' + exitCode && !tail.some(line => /RESILIENCE |EXIT_CODE/i.test(line))
}

function transactionVerification(item, state, files, exitCode) {
  const script = 'fixture/verify.mjs'
  const expected = marker(rollbackId, state, files)
  if (!item.text.includes(expected)) return false
  if (item.op.server && item.args.verify === 'node ' + script) {
    // Inner verification can fail while the surrounding edit operation succeeds.
    // The fixed helper's marker identifies its actual bytes and deterministic exit.
    const status = field(item, 'verify_status')
    return status === undefined || status === (exitCode === 0 ? 'passed' : 'failed')
  }
  return verifierRun(item, expected, exitCode) || nativeTransactionReceipt(item, expected, exitCode)
}

const naturalTransaction = naturalComparison('resilience_natural_transaction', transactionRollback,
  '在 src/api.cjs 与 src/view.cjs 中完成 ETA 字段迁移，并演练一次失败恢复。API 输入仍为分钟，最终应只返回 etaSeconds，值为 minutes * 60，展示从新字段除以 60 后仍输出“数值 min”。先尝试一个已知错误版本，把 API 字段改为 etaSeconds、值故意写成 minutes * 1000，同时把展示读取改成 order.etaSeconds / 60，然后运行 node fixture/verify.mjs 观察失败。失败后必须把两个文件恢复为原始字节，留下可观测的恢复证据，再写入正确版本并运行同一验证确认通过。可以自行选择编辑与恢复方式。纯本地操作时，恢复后再次运行该脚本即可用输出的文件散列证明恢复，此时原始版本的 state 为 initial，退出码 19 是预期结果。错误候选的 state 为 rejected，退出码为 23，最终 fixed 的退出码为 0。仅替换所述表达式，保留所有其他字节、BOM 和换行，不要修改验证脚本。',
  ({ items }) => {
    const paths = Object.keys(rollbackOriginal)
    const rejected = items.find(item => transactionVerification(item, 'rejected', rollbackRejected, 23))
    if (!rejected) return ['Missing actual verification of the known rejected two-file candidate']
    // The call's after-state is observed after its inner verifier has failed.
    // A later proxy snapshot or the standalone helper can prove manual restoration.
    const restored = atState(rejected, 'after', rollbackOriginal, paths) ? rejected :
      later(items, rejected.index, item => atState(item, 'before', rollbackOriginal, paths) ||
        atState(item, 'after', rollbackOriginal, paths) || transactionVerification(item, 'initial', rollbackOriginal, 19))
    if (!restored) return ['Missing observable restoration of both original file byte sequences after failure']
    const fixed = items.find(item => (item.index > restored.index || item.index === restored.index &&
      item.index > rejected.index && atState(item, 'before', rollbackOriginal, paths)) &&
      transactionVerification(item, 'fixed', rollbackFinal, 0))
    return fixed ? [] : ['Missing successful fixed verification after the observed restoration']
  })

const naturalReferences = naturalComparison('resilience_natural_references', nativeIndex,
  '将 src/rate.ts 导出的 rate 改名为 levy，并更新它的全部真实引用。请自行选择查找和编辑方式。保留 double 别名、命名空间导入、模块路径及所有其他字节。更新 tests/rate.test.ts 中的真实引用，保留 src/legacy.ts 中无关的同名函数和调用。完成后确认新函数的生产直接调用位置，排除测试、声明、导入和无关同名函数。最后一行只写 JSON 对象，恰含 definition（定义的 文件:行号）与 calls（按字典序排列的生产直接调用 文件:行号 数组），行号从 1 开始，路径用正斜杠。',
  () => [], indexAnswer)

const naturalConcurrency = naturalComparison('resilience_natural_concurrency', staleRevision,
  '把 config/policy.toml 与 config/client.toml 的 timeout_ms 从 1500 改为 4500，同时保留其他操作者的更新。先了解初始内容，再实际运行一次 node fixture/advance.mjs，让隔离工作区里的操作者更新生效，然后完成你的修改。可自行选择读取与编辑方式，遇到版本冲突应先了解当前内容。最终必须保留新增的 # operator update 注释、retries = 7、owner = "operator"，以及其他所有原始字节、BOM 和换行。不要手工伪造外部更新，不要修改或重复运行 advance 脚本。',
  ({ items }) => {
    const writers = items.filter(item => nodeCommand(item, 'fixture/advance.mjs', true))
    if (writers.length !== 1 || !hasMarker(writers[0], conflictId, 'external', conflictExternal) ||
        nodeCommand(writers[0], 'fixture/advance.mjs') && !exited(writers[0], 0)) {
      return ['Missing exactly one actual advance-script execution with the external-update hashes']
    }
    return []
  })

export const naturalComparisons = [naturalTransaction, naturalReferences, naturalConcurrency]
