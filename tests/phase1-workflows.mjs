import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { buildIsolatedEnv } from './sandbox-env.mjs'
import { NativeStdioMcpClient, toolText } from './shell-blackbox/client.mjs'

const root = fileURLToPath(new URL('../', import.meta.url))
const executable = resolve(process.env.AGYRS_UNIFIED_BIN || join(root, 'target/drill/agyrs.exe'))
const wireLimit = 9800
const jsonBytes = value => Buffer.byteLength(JSON.stringify(value))
const ratio = (part, whole) => whole ? part / whole : 0

// The external repair runner appends these argv entries to codex exec or agy --print.
// Approval is scoped to the agyrs plugin for this invocation in an isolated snapshot.
function repairHostArgs() {
  const actions = ['checkpoint', 'apply_edits', 'exec']
  const tools = [
    'analyze', 'inspect', 'batch_search', 'quick_outline', 'read_slices', 'changes',
    'trace', 'log_read', 'verify_delta', ...actions,
  ]
  const server = 'plugins.agyrs@agyrs-local.mcp_servers.agyrs'
  // Antigravity's allow list only preapproves calls. Block the other default
  // tools explicitly so both hosts can invoke the same agyrs operations.
  const rule = name => 'mcp(agyrs_agyrs/' + name + ')'
  const permissions = {
    allow: tools.map(rule),
    deny: ['rename_symbol', 'code_actions', 'exec_batch'].map(rule),
  }
  return {
    codex: [
      '--sandbox', 'workspace-write', '-c', server + '.enabled_tools=' + JSON.stringify(tools),
      ...actions.flatMap(name => ['-c', server + '.tools.' + name + '.approval_mode="approve"']),
    ],
    agy: ['--mode', 'accept-edits', '--settings', JSON.stringify({ permissions })],
  }
}

if (process.argv.includes('--host-args')) {
  console.log(JSON.stringify(repairHostArgs()))
  process.exit(0)
}

function counters() {
  return { calls: 0, parameterRetries: 0, contextBytes: 0, repeatedLineBytes: 0, lineBytes: 0 }
}

function measure(counts) {
  return {
    ...counts,
    repeatedContentRatio: ratio(counts.repeatedLineBytes, counts.lineBytes),
    parameterRetryRate: ratio(counts.parameterRetries, counts.calls),
  }
}

function tools(client, counts) {
  const seen = new Set()
  async function call(name, args, alternate) {
    const params = { name, arguments: args }
    counts.calls++
    counts.contextBytes += jsonBytes(params)
    const id = client.nextId
    const result = await client.callTool(params).catch(error => ({
      code: error.code, message: error.message, data: error.data,
    }))
    counts.contextBytes += jsonBytes(result)
    const text = toolText(result)
    for (const raw of text.split(/\r?\n/)) {
      const line = raw.replace(/^\s*>?\d+(?:[:\-]|\s+\|)/u, '').trim()
      if (!line) continue
      counts.lineBytes += Buffer.byteLength(line)
      if (seen.has(line)) counts.repeatedLineBytes += Buffer.byteLength(line)
      seen.add(line)
    }
    if (result.isError || !result.content) {
      if (alternate && (result.code === -32602 || /unknown (?:field|key)|unsupported parameter|validation failed|invalid params/i.test(text))) {
        counts.parameterRetries++
        return call(name, alternate)
      }
      throw new Error(`${name}: ${text}`)
    }
    assert.ok(jsonBytes({ jsonrpc: '2.0', id, result }) <= wireLimit, `${name} exceeded wire budget`)
    return { text, data: result.structuredContent }
  }

  async function read(path) {
    const reply = await call('read_slices', { slices: [{ path }] })
    return { ...reply, rev: revision(reply.text) }
  }

  async function edit(...edits) {
    const { data } = await call('apply_edits', { strict_rev: true, edits })
    assert.equal(data.write, 'applied')
    for (const { path, expected_rev } of edits) {
      assert.match(data.revisions[path], /^[0-9a-f]{12}$/)
      assert.notEqual(data.revisions[path], expected_rev)
    }
  }

  async function shell(name, args) {
    return JSON.parse((await call(name, args)).text)
  }

  return { call, read, edit, shell }
}

function revision(text) {
  const rev = text.match(/\[rev:([0-9a-f]{12})/u)?.[1]
  assert.ok(rev, `Missing source revision: ${text}`)
  return rev
}

const tasks = [
  {
    name: 'Prevent coupon overdraw',
    files: {
      'src/cart/prices.js': `/** Coupon applied to item subtotal */
function netAmount(price, discount) { return price - discount }
function quote(price, discount) { return netAmount(price, discount) }
module.exports = quote
`,
      'src/archive.js': 'function netAmountLegacy(price) { return price }\n',
    },
    oracle: `const quote = require('./src/cart/prices'); assert.equal(quote(50, 55), 0); assert.equal(quote(60, 9), 51)`,
    async solve({ call, edit }) {
      const found = await call('batch_search', { queries: [{ type: 'symbol', pattern: 'cart coupon net amount' }] })
      const match = found.text.match(/^(.+\.js):\d+: \S+ (\w+)$/m)
      assert.ok(match, found.text)
      const [, path, symbol] = match
      const { text } = await call('inspect', { path, symbol })
      assert.match(text, /\[static\] Definition/)
      assert.match(text, /\bquote\b/)
      assert.match(text, /return price - discount/)
      await edit({ path, expected_rev: revision(text), target: 'price - discount', replacement: 'Math.max(0, price - discount)' })
    },
  },
  {
    name: 'Honor inclusive free-shipping threshold',
    files: {
      'shipping.js': `function qualifies(total) { return total > 100 }
function shipping(total) {
  return qualifies(total) ? 0 : 8
}
module.exports = shipping
`,
    },
    oracle: `const fee = require('./shipping'); assert.equal(fee(100), 0); assert.equal(fee(99), 8); assert.equal(fee(101), 0)`,
    async solve({ call, edit }) {
      const path = 'shipping.js'
      const { text } = await call('inspect', { path, line: 3 })
      assert.match(text, /function qualifies\(total\)/)
      assert.doesNotMatch(text, /\[semantic\]/)
      await edit({ path, expected_rev: revision(text), target: 'total > 100', replacement: 'total >= 100' })
    },
  },
  {
    name: 'Clamp page sizes to 1..100 without losing BOM or CRLF',
    files: {
      'limits.js': '\uFEFFconst LIMIT = 10\r\nfunction clamp(size) { return size }\r\nmodule.exports = clamp\r\n',
    },
    oracle: `const clamp = require('./limits'); assert.equal(clamp(0), 1); assert.equal(clamp(200), 100); assert.equal(clamp(7), 7)`,
    async solve({ read, edit, cwd }) {
      const path = 'limits.js'
      const { text, rev } = await read(path)
      assert.match(text, /const LIMIT = 10/)
      await edit({
        path, expected_rev: rev,
        replace_symbol: 'clamp', replacement: 'function clamp(size) { return Math.max(1, Math.min(size, LIMIT)) }',
        hunks: [{ target: 'const LIMIT = 10', replacement: 'const LIMIT = 100' }],
      })
      const source = readFileSync(join(cwd, path), 'utf8')
      assert.ok(source.startsWith('\uFEFF'))
      assert.doesNotMatch(source, /(?<!\r)\n/)
    },
  },
  {
    name: 'Replace obsolete truncation with a cents rounding helper',
    files: {
      'invoice.js': `function truncate(price) { return Math.floor(price * 100) }
function taxRate() { return 0.2 }
function invoice(price) { return truncate(price) }
module.exports = { invoice, taxRate }
`,
    },
    oracle: `const api = require('./invoice'); assert.equal(api.invoice(1.239), 124); assert.equal(api.invoice(1.231), 123); assert.equal(api.taxRate(), 0.2)`,
    async solve({ read, edit, cwd }) {
      const path = 'invoice.js'
      const { rev, text } = await read(path)
      assert.match(text, /function truncate/)
      await edit(
        { path, expected_rev: rev, delete_symbol: 'truncate' },
        { path, insert_symbol: 'taxRate', insert: 'after', replacement: 'function cents(price) { return Math.round(price * 100) }' },
        { path, target: 'return truncate(price)', replacement: 'return cents(price)' },
      )
      assert.doesNotMatch(readFileSync(join(cwd, path), 'utf8'), /truncate/)
    },
  },
  {
    name: 'Migrate both ends of a delivery ETA field from minutes to seconds',
    files: {
      'api.js': 'function eta(minutes) { return { etaMinutes: minutes } }\nmodule.exports = eta\n',
      'view.js': 'function display(order) { return order.etaMinutes + " min" }\nmodule.exports = display\n',
    },
    oracle: `const item = require('./api')(3); assert.deepEqual(item, { etaSeconds: 180 }); assert.equal(require('./view')(item), '3 min')`,
    async solve({ call, edit }) {
      const matches = await call('batch_search', { queries: [{ type: 'text', pattern: 'etaMinutes' }] })
      assert.match(matches.text, /api\.js/)
      assert.match(matches.text, /view\.js/)
      const slices = [{ path: 'api.js', symbol: 'eta' }, { path: 'view.js', symbol: 'display' }]
      const { text } = await call('read_slices', { slices }, { slices: slices.map(({ path }) => ({ path })) })
      const rev = path => revision(text.split('\n').find(line => line.includes(path) && line.includes('[rev:')) ?? '')
      await edit(
        { path: 'api.js', expected_rev: rev('api.js'), target: 'etaMinutes: minutes', replacement: 'etaSeconds: minutes * 60' },
        { path: 'view.js', expected_rev: rev('view.js'), target: 'order.etaMinutes', replacement: 'order.etaSeconds / 60' },
      )
    },
  },
  {
    name: 'Correct an outlier in a paged regional tariff table',
    files: {
      'rates.js': `module.exports = {\n${Array.from({ length: 64 }, (_, index) => `  region_${index}: { fee: ${index === 60 ? -1 : 10}, taxable: true },`).join('\n')}\n}\n`,
    },
    oracle: `const rates = require('./rates'); assert.equal(Object.keys(rates).length, 64); for (const rate of Object.values(rates)) assert.deepEqual(rate, { fee: 10, taxable: true })`,
    async solve({ call, edit }) {
      const path = 'rates.js'
      let page = await call('read_slices', { slices: [{ path }], max_chars: 1200 })
      const rev = revision(page.text)
      assert.equal(page.data.complete, false)
      let remaining = 67
      while (!page.data.complete) {
        const { cursor } = page.data
        assert.equal(cursor.tool, 'read_slices')
        assert.equal(cursor.arguments.slices[0].expected_rev, rev)
        assert.ok(page.data.remaining > 0 && page.data.remaining < remaining)
        remaining = page.data.remaining
        page = await call(cursor.tool, cursor.arguments)
        assert.equal(revision(page.text), rev)
      }
      const target = page.text.match(/region_\d+: \{ fee: -1/)?.[0]
      assert.ok(target, page.text)
      await edit({ path, expected_rev: rev, target, replacement: target.replace('-1', '10') })
    },
  },
  {
    name: 'Repair a syntax error discovered via dirty-file diagnostics',
    files: { 'charge.js': 'function charge(count, price) { return count * ; }\nmodule.exports = charge\n' },
    oracle: `const charge = require('./charge'); assert.equal(charge(3, 9), 27); assert.equal(charge(0, 99), 0)`,
    async solve({ call, read, edit }) {
      const args = { action: 'diagnostics' }
      const before = await call('analyze', args)
      const issue = before.data.diagnostics[0]
      assert.equal(issue.mode, 'tree-sitter')
      const { rev, text } = await read(issue.path)
      assert.match(text, /count \* ;/)
      await edit({ path: issue.path, expected_rev: rev, target: 'count * ;', replacement: 'count * price;' })
      const after = await call('analyze', args)
      assert.equal(after.data.total, 0)
      assert.match(after.text, /charge\.js/)
    },
  },
]

// Keep the original coding baseline separate from workflows that invoke the terminal.
const terminalTasks = [
  {
    name: 'Diagnose a failing stock check from the full test log and rerun after editing',
    files: {
      'stock.js': 'function canShip(stock, count) { return stock >= count }\nmodule.exports = canShip\n',
      'stock.test.cjs': `const test = require('node:test')
const canShip = require('./stock')
for (let n = 1; n <= 64; n++) {
  test('accept shipment with exactly the requested amount in stock ' + n, () => {
    if (!canShip(n, n)) throw Error('exact order refused')
  })
}
test('reject empty order', () => {
  if (canShip(8, 0)) throw Error('empty order accepted')
})
`,
    },
    oracle: `const ship = require('./stock'); assert.equal(ship(5, 0), false); assert.equal(ship(2, 2), true); assert.equal(ship(1, 2), false)`,
    async solve({ shell, call, read, edit, cwd }) {
      const check = () => shell('exec', { cwd, command: 'node --test stock.test.cjs' })
      const failed = await check()
      assert.equal(failed.exit_code, 1)
      assert.match(failed.verify_summary, /fail 1|empty order/)
      assert.ok(failed.log_id)
      let page = await shell('log_read', { log_id: failed.log_id, stream: 'stdout', offset_bytes: 0, options: { tail_bytes: 2048 } })
      assert.equal(page.complete, false)
      const total = page.stdout_bytes
      let raw = page.stdout
      while (!page.complete) {
        assert.ok(Buffer.byteLength(raw) < total)
        assert.equal(page.cursor.tool, 'log_read')
        assert.equal(page.cursor.arguments.offset_bytes, Buffer.byteLength(raw))
        page = await shell(page.cursor.tool, page.cursor.arguments)
        assert.ok(page.stdout)
        raw += page.stdout
      }
      assert.equal(Buffer.byteLength(raw), total)
      assert.match(raw, /empty order accepted/)
      assert.match(raw, /\bfail 1\b/)
      const found = await call('batch_search', { queries: [{ type: 'text', pattern: 'function canShip' }] })
      assert.match(found.text, /stock\.js/)
      const { rev } = await read('stock.js')
      await edit({ path: 'stock.js', expected_rev: rev, target: 'stock >= count', replacement: 'count > 0 && stock >= count' })
      const passed = await check()
      assert.equal(passed.exit_code, 0)
      assert.ok(passed.verify_summary && passed.log_id)
      // The summary can omit totals. Check the runner's final counts in its original output.
      const tail = await shell('log_read', { log_id: passed.log_id, stream: 'stdout', options: { tail_lines: 12 } })
      assert.match(tail.stdout, /\bpass 65\b/)
      assert.match(tail.stdout, /\bfail 0\b/)
    },
  },
  {
    name: 'Build a missing local override from a UTF-8 defaults file',
    files: { 'defaults.tsv': 'region\tlimit\r\n北京\t50\r\n香港\t30\r\n' },
    oracle: `const fs = require('node:fs'); assert.ok(fs.existsSync('local.tsv')); assert.equal(fs.readFileSync('local.tsv', 'utf8'), '北京\\t75\\r\\n')`,
    async solve({ shell, edit, cwd }) {
      const run = command => shell('exec', { cwd, shell: 'bash', command })
      const preview = 'test -f local.tsv && head -n 1 local.tsv'
      const missing = await run(preview)
      assert.equal(missing.exit_code, 1)
      assert.equal(missing.stdout ?? '', '')
      assert.equal(missing.stderr ?? '', '')
      const row = await run('cat defaults.tsv | head -2 | tail -1')
      assert.equal(row.exit_code, 0)
      assert.equal(row.stdout, '北京\t50\r\n')
      await edit({ path: 'local.tsv', create: row.stdout.replace('50', '75') })
      const ready = await run(preview)
      assert.equal(ready.exit_code, 0)
      assert.equal(ready.stdout, '北京\t75\r\n')
    },
  },
]

async function run(task, overrides) {
  const counts = counters()
  const state = mkdtempSync(join(realpathSync.native(tmpdir()), 'agyrs-phase1-'))
  const cwd = join(state, 'repo')
  const client = new NativeStdioMcpClient({ name: 'phase1-benchmark', version: '1' }, { timeoutMs: 15000 })
  let failure
  try {
    const env = buildIsolatedEnv(state, {
      AGYRS_MAX_INLINE_BYTES: String(wireLimit), AGYRS_LSP_DISABLE: '1', AGYRS_HOT_RELOAD: '0',
      AGYRS_INDEX_DISK_CACHE: '0', GIT_CONFIG_NOSYSTEM: '1', GIT_CONFIG_GLOBAL: join(state, 'gitconfig'),
      ...overrides,
    }, Object.fromEntries(Object.entries(process.env).filter(([key]) => !/^(AGYRS_|GIT_|NODE_OPTIONS$)/i.test(key))))
    for (const [path, source] of Object.entries(task.files)) {
      const file = join(cwd, path)
      mkdirSync(dirname(file), { recursive: true })
      writeFileSync(file, source)
    }
    const options = { cwd, env, encoding: 'utf8', windowsHide: true, timeout: 15000 }
    const git = spawnSync('git', ['init', '--quiet', '--template='], options)
    assert.ifError(git.error)
    assert.equal(git.status, 0, git.stderr)
    const check = () => spawnSync(process.execPath, ['-e', `const assert = require('node:assert/strict'); ${task.oracle}`], options)
    const before = check()
    assert.ifError(before.error)
    assert.notEqual(before.status, 0, 'Fixture already passes its oracle')
    assert.match(before.stderr, /AssertionError|SyntaxError/)
    await client.connect({ command: executable, args: ['mcp', '--workspace', cwd], cwd, env })
    await task.solve({ ...tools(client, counts), cwd })
    const after = check()
    assert.ifError(after.error)
    assert.equal(after.status, 0, after.stderr)
  } catch (error) {
    failure = error.message
  } finally {
    try { await client.close() } finally {
      assert.equal(realpathSync.native(state), state)
      rmSync(state, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
    }
  }
  return { name: task.name, solved: !failure, firstPass: !failure && !counts.parameterRetries, failure, ...measure(counts) }
}

async function replaySlices() {
  const ranges = [
    ['crates/agyrs-core/src/limits.rs', 1], ['crates/agyrs-core/src/budget.rs', 716],
    ['crates/agyrs-mcp/src/protocol.rs', 730], ['crates/agyrs-app/src/session.rs', 444],
    ['crates/agyrs-mcp/src/tools.rs', 587], ['crates/agyrs-analyze/src/dispatch.rs', 50],
    ['crates/agyrs-outline/src/slices/render.rs', 538], ['crates/agyrs-outline/src/slices/mod.rs', 545],
    ['crates/agyrs-shell/src/shared/schemas.rs', 394], ['crates/agyrs-mcp/src/changes.rs', 338],
    ['README.zh-CN.md', 180], ['skills/agyrs-edit-shell/SKILL.md', 10],
  ]
  const state = realpathSync.native(mkdtempSync(join(tmpdir(), 'agyrs-read-replay-')))
  const cwd = join(state, 'source')
  const sources = new Map()
  try {
    for (const [path] of ranges) {
      const file = spawnSync('git', ['show', `8401679:${path}`], { cwd: root, windowsHide: true })
      assert.equal(file.status, 0, file.stderr.toString())
      mkdirSync(dirname(join(cwd, path)), { recursive: true })
      writeFileSync(join(cwd, path), file.stdout)
      sources.set(path, file.stdout.toString())
    }
    // The smaller baseline specified only a byte count. Use a deterministic UTF-8 fixture.
    const short = Array.from({ length: 160 }, (_, i) => `${i}`.padEnd(i < 16 ? 66 : 65, 'x') + '\n').join('')
    assert.equal(Buffer.byteLength(short), 10576)
    sources.set('small.txt', short)
    writeFileSync(join(cwd, 'small.txt'), short)
    const samples = [ranges.map(([path, start_line]) => ({ path, start_line, end_line: start_line + 19 })),
      [{ path: 'small.txt', start_line: 1, end_line: 160 }]]
    for (const host of ['Antigravity', 'codex']) {
      for (const cap of [10200, 16384, 24576, 32768]) {
        const env = buildIsolatedEnv(state, {
          AGYRS_OUTPUT_PROFILE: 'adaptive', AGYRS_MAX_INLINE_BYTES: String(cap), AGYRS_LSP_DISABLE: '1',
        })
        const client = new NativeStdioMcpClient({ name: host, version: '1' })
        try {
          await client.connect({ command: executable, args: ['mcp', '--workspace', cwd, '--profile', 'code', '--read-only'], cwd, env })
          for (const slices of samples) {
            for (const temperature of ['cold', 'warm']) {
              const pending = new Map()
              for (const { path, start_line, end_line } of slices) {
                const lines = sources.get(path).split('\n')
                for (let n = start_line; n <= end_line; n++) pending.set(`${path}:${n}`, lines[n - 1])
              }
              const rows = pending.size
              const pages = []
              const start = performance.now()
              let requestBytes = 0, responseBytes = 0, duplicateBytes = 0
              let args = { slices }
              do {
                const before = pending.size
                const params = { name: 'read_slices', arguments: args }
                const id = client.nextId
                requestBytes += jsonBytes({ jsonrpc: '2.0', id, method: 'tools/call', params })
                const result = await client.callTool(params)
                const size = jsonBytes({ jsonrpc: '2.0', id, result })
                assert.ok(size <= cap && !result.isError, `read_slices ${size}/${cap}`)
                responseBytes += size
                const fallback = result.content.map(item => item.text).join('\n')
                const { complete, cursor } = result.structuredContent
                if (result.structuredContent.text === fallback) duplicateBytes += Buffer.byteLength(fallback)
                let path
                for (const line of toolText(result).split('\n')) {
                  const header = /^(?:== )?(.+?)(?: L\d+-L\d+)? \[rev:([0-9a-f]{12}),/.exec(line)
                  if (header) {
                    path = header[1]
                    assert.equal(header[2], createHash('sha256').update(sources.get(path)).digest('hex').slice(0, 12))
                  }
                  const row = /^(\d+):(.*)$/.exec(line)
                  if (!row) continue
                  const key = `${path}:${row[1]}`
                  assert.equal(row[2], pending.get(key), `Missing or duplicate ${key}`)
                  pending.delete(key)
                }
                pages.push(before - pending.size)
                assert.ok(pending.size < before, 'Cursor made no progress')
                assert.equal(complete, pending.size === 0)
                args = cursor?.arguments
              } while (args)
              assert.equal(pending.size, 0)
              if (cap >= 24576) assert.equal(pages.length, 1)
              assert.equal(duplicateBytes, 0)
              console.log(JSON.stringify({ host, cap, temperature, rows, pages, requestBytes, responseBytes,
                duplicateBytes, hostTokens: null, elapsedMs: Math.round(performance.now() - start) }))
            }
          }
        } finally { await client.close() }
      }
    }
  } finally {
    assert.equal(realpathSync.native(state), state)
    rmSync(state, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
  }
}

assert.ok(existsSync(executable), `Build the worktree binary or set AGYRS_UNIFIED_BIN: ${executable}`)
if (process.argv.includes('--slices')) {
  await replaySlices()
  process.exit(0)
}
async function runGroup(group, overrides) {
  const results = []
  const totals = counters()
  for (const task of group) {
    const result = await run(task, overrides)
    results.push(result)
    for (const key of Object.keys(totals)) totals[key] += result[key]
  }
  const firstPassRate = ratio(results.filter(result => result.firstPass).length, group.length)
  if (firstPassRate !== 1) process.exitCode = 1
  return { results, summary: { firstPassRate, ...measure(totals) } }
}

const coding = await runGroup(tasks)
const terminal = await runGroup(terminalTasks, {
  AGYRS_SHELL_STRUCTURED_CONTENT: '0', AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: '4096',
  NODE_TEST_CONTEXT: null,
})
console.log(JSON.stringify({ executable, wireLimit, ...coding, terminal }, null, 2))
