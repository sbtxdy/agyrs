import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import {
  existsSync, mkdirSync, readdirSync, readFileSync, realpathSync, renameSync, statSync, symlinkSync, utimesSync, writeFileSync,
} from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'
import test from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
import { NativeStdioMcpClient } from '../shell-blackbox/client.mjs'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import { call, connect, edited, editRequest, executable, options, original, text, until } from './support.mjs'

const digest = bytes => createHash('sha256').update(bytes).digest('hex')
const inputs = ['check.mjs', 'settings.json']
const preverify = { test: 'check.mjs', inputs, timeout_ms: 10_000 }
const imports = [
  "import assert from 'node:assert/strict'",
  "import { existsSync, readFileSync, writeFileSync } from 'node:fs'",
  "import test from 'node:test'",
  "const read = path => readFileSync(path, 'utf8')",
  '',
].join('\n')

async function fixture(t, args = []) {
  // Preverification requires a canonical workspace even when TEMP is an 8.3 alias.
  const { dir, state, pluginData, client } = await connect(t, args, realpathSync.native(tmpdir()), { NODE_OPTIONS: '--no-warnings' })
  const scope = { cwd: dir, session_id: 'preverify-owner' }
  const path = file => join(dir, file)
  const read = (file = 'subject.txt') => readFileSync(path(file), 'utf8')
  const put = (file, body) => writeFileSync(path(file), body)
  const check = body => put('check.mjs', imports + body)
  put('settings.json', '{"limit":40}\r\n')
  check("test('limit', () => assert.ok(read('subject.txt').length < JSON.parse(read('settings.json')).limit))")

  const root = join(pluginData, 'preverify')
  const scratch = () => existsSync(root) ? readdirSync(root) : []
  const request = extra => editRequest(dir, { ...scope, dry_run: true, preverify, ...extra })
  const apply = async (args, reject = false) => {
    const result = await call(client, 'apply_edits', { ...scope, ...args })
    const message = text(result)
    assert.equal(Boolean(result.isError), reject, message)
    const data = result.structuredContent
    if (reject) {
      assert.ok(!data?.candidate_id && !data?.plan_id, message)
      assert.notEqual(data?.effects, 'applied', message)
    }
    assert.deepEqual(scratch(), [], 'private copies must be removed before returning')
    return { ...data, message }
  }
  const preview = async (extra, comparison = 'both_passed') => {
    const data = await apply(request(extra))
    const proof = data.preverify
    assert.match(data.candidate_id, /^[0-9a-f]{64}$/, data.message)
    assert.ok(!data.plan_id, data.message)
    assert.equal(proof.status, 'passed')
    assert.equal(proof.baseline.tool, proof.candidate.tool)
    assert.ok(data.message.includes(data.candidate_id), data.message)
    assert.equal(data.write, 'preview')
    assert.equal(proof.comparison, comparison)
    assert.equal(proof.baseline.status, comparison === 'fixed' ? 'failed' : 'passed')
    assert.equal(proof.candidate.status, 'passed')
    assert.equal(proof.candidate.tests_sha256, proof.baseline.tests_sha256)
    assert.match(proof.baseline.tests_sha256, /^[0-9a-f]{64}$/)
    for (const run of [proof.baseline, proof.candidate]) {
      assert.ok(run.tests > 0 && run.tool)
      assert.match(run.output_sha256, /^[0-9a-f]{64}$/)
      assert.equal(run.exit_code === 0, run.status === 'passed')
    }
    return data
  }
  const rollback = async () => {
    const result = await call(client, 'checkpoint', { ...scope, action: 'rollback', target: 'last' })
    assert.ok(!result.isError, text(result))
  }
  return { client, dir, state, scope, path, read, put, check, request, apply, preview, rollback, root, scratch }
}

test('candidate_id stays with its issuing MCP process even in the same workspace and session', options, async t => {
  const { dir, state, scope, preview, apply, read } = await fixture(t)
  const { candidate_id } = await preview()
  const peer = new NativeStdioMcpClient({ name: 'preverify-peer', version: '1' })
  try {
    await peer.connect({
      command: executable, args: ['mcp', '--workspace', dir], cwd: dir,
      env: buildIsolatedEnv(join(state, 'peer'), { NODE_TEST_CONTEXT: null }),
    })
    const rejected = await call(peer, 'apply_edits', { ...scope, candidate_id })
    assert.equal(rejected.isError, true, text(rejected))
    assert.equal(rejected.structuredContent.effects, 'none')
    assert.equal(rejected.structuredContent.preverify.status, 'expired')
    assert.equal(read(), original)
  } finally {
    await peer.close()
  }
  await apply({ candidate_id })
  assert.equal(read(), edited)
})

test('a candidate cannot outlive a withdrawn or redirected workspace root', options, async t => {
  const { dir, state, scope, request, read } = await fixture(t)
  const peer = new NativeStdioMcpClient({ name: 'preverify-roots', version: '1' }, {
    capabilities: { roots: { listChanged: true } },
  })
  let roots = [dir]
  peer.setRequestHandler('roots/list', () => ({ roots: roots.map(p => ({ uri: pathToFileURL(p).href })) }))
  const declare = async paths => {
    roots = paths
    await peer.notify('notifications/roots/list_changed', {})
  }
  try {
    await peer.connect({
      command: executable, args: ['mcp', '--tools', 'apply_edits,exec'], cwd: dir,
      env: buildIsolatedEnv(join(state, 'root-peer'), { NODE_TEST_CONTEXT: null }),
    })
    for (const paths of [[], [state], [dir]]) {
      await declare([dir])
      const preview = await call(peer, 'apply_edits', request())
      const candidate_id = preview.structuredContent?.candidate_id
      assert.ok(candidate_id, text(preview))
      await declare(paths)
      const result = await call(peer, 'apply_edits', { ...scope, candidate_id })
      const withdrawn = !paths.includes(dir)
      assert.equal(Boolean(result.isError), withdrawn, text(result))
      assert.equal(result.structuredContent.preverify.status, withdrawn ? 'stale' : 'committed')
      assert.equal(read(), withdrawn ? original : edited)
    }
  } finally {
    await peer.close()
  }
})

test('preverify requires both edit and execution privileges, including at dispatch', options, async t => {
  for (const args of [['--profile', 'code'], ['--read-only']]) {
    const { client, request, read, apply } = await fixture(t, args)
    const tool = (await client.listTools()).tools.find(t => t.name === 'apply_edits')
    if (args[0] === '--read-only') {
      assert.equal(tool, undefined)
      assert.match((await apply(request(), true)).message, /MCP error -32602: Tool apply_edits not found/)
    } else {
      const fields = tool.inputSchema.properties
      assert.ok(!fields.preverify && !fields.candidate_id)
      assert.match((await apply(request(), true)).message, /Command execution is disabled/)
      assert.match((await apply({ candidate_id: 'a'.repeat(64) }, true)).message, /Command execution is disabled/)
    }
    assert.equal(read(), original)
  }
  const restricted = await fixture(t, ['--read-only-dir', '.'])
  assert.match((await restricted.apply(restricted.request(), true)).message, /read-only directory/i)
  assert.equal(restricted.read(), original)
})

test('preverify cannot silently fall through to a direct write or an ordinary plan', options, async t => {
  const { dir, request, apply, read } = await fixture(t)
  const direct = editRequest(dir)
  for (const [fields, reason] of [
    [{ test: 'my test.mjs', inputs: ['my test.mjs'] }, /preverify.test.*ASCII/],
    [{ inputs: ['settings.json'] }, /preverify.test.*preverify.inputs/],
    [{ timeout_ms: 999 }, /preverify.timeout_ms.*1000.*150000/],
  ]) {
    const rejected = await apply(request({ preverify: { ...preverify, ...fields } }), true)
    assert.match(rejected.message, reason)
    assert.equal(read(), original)
  }
  for (const invalid of [
    { ...direct, preverify }, { ...direct, preverify: null }, { ...direct, candidate_id: null },
    request({ best_effort: true }), request({ verify: 'node --version' }),
    request({ session_id: 's'.repeat(4097) }),
    request({ edits: [{ path: 'check.mjs', target: 'limit', replacement: 'other', replace_all: true }] }),
    ...[[...inputs, 'missing.txt'], [...inputs, '../outside.txt'], [...inputs, 'Subject.txt']].map(files =>
      request({ preverify: { ...preverify, inputs: files } })),
  ]) {
    await apply(invalid, true)
    assert.equal(read(), original)
  }
  const plan = await apply({ ...direct, dry_run: true })
  assert.ok(plan.plan_id && !plan.candidate_id && !plan.preverify)
  await apply({ candidate_id: plan.plan_id }, true)
  assert.equal(read(), original)
  await apply({ plan_id: plan.plan_id })
  assert.equal(read(), edited)
})

test('preverify uses private declared inputs and commits the exact verified bytes once', options, async t => {
  const { put, path, check, preview, apply, read, rollback } = await fixture(t)
  const before = '\uFEFForiginal\r\n原文\r\n'
  const after = before.replace('original', 'edited')
  put('subject.txt', before)
  put('other.txt', 'original\n')
  put('unlisted.txt', 'private')
  check([
    "test('isolated copy', () => {",
    "  assert.equal(process.env.NODE_OPTIONS, undefined)",
    "  assert.equal(existsSync('unlisted.txt'), false)",
    "  assert.throws(() => writeFileSync('subject.txt', 'tampered'), { code: 'ERR_ACCESS_DENIED' })",
    "  assert.throws(() => read(" + JSON.stringify(path('settings.json')) + "), { code: 'ERR_ACCESS_DENIED' })",
    "  assert.equal(JSON.parse(read('settings.json')).limit, 40)",
    "  const value = read('other.txt')",
    "  assert.ok(['original\\n', 'edited\\n'].includes(value))",
    "  assert.equal(read('subject.txt'), value === 'original\\n' ? " + JSON.stringify(before) + ' : ' + JSON.stringify(after) + ')',
    '})',
  ].join('\n'))
  const edits = ['subject.txt', 'other.txt'].map(path => ({ path, target: 'original', replacement: 'edited' }))
  const first = await preview({ edits })
  const files = first.preverify.files
  assert.deepEqual(files.map(f => f.path).sort(), [...inputs, 'subject.txt', 'other.txt'].sort())
  for (const f of files) assert.equal(f.before, digest(readFileSync(path(f.path))), f.path)
  assert.equal(read(), before)
  assert.equal(read('other.txt'), original)
  const candidate_id = first.candidate_id
  await apply({ candidate_id, session_id: 'other-owner' }, true)
  await apply({ candidate_id, edits }, true)
  await apply({ plan_id: candidate_id }, true)
  assert.equal(read(), before)
  assert.equal(read('other.txt'), original)
  const committed = await apply({ candidate_id: candidate_id.toUpperCase() })
  assert.equal(committed.candidate_id, candidate_id)
  assert.equal(read(), after)
  assert.equal(read('other.txt'), edited)
  for (const f of files) assert.equal(f.after, digest(readFileSync(path(f.path))), f.path)
  await rollback()
  const replay = await apply({ candidate_id }, true)
  assert.equal(replay.preverify.status, 'expired')
  assert.equal(read(), before)
  assert.equal(read('other.txt'), original)
})

test('preverify reports redirected targets and drifted dependencies together', options, async t => {
  const { path, state, put, read, check, preview, apply } = await fixture(t)
  for (const [dir, dest] of [['external', join(state, 'other')], ['internal', path('other')]]) {
    mkdirSync(path(dir))
    const target = `${dir}/file.txt`
    put(target, original)
    check(`test('pair', () => assert.ok(read('${target}').length < JSON.parse(read('settings.json')).limit))`)
    const { candidate_id } = await preview({ edits: [{ path: target, target: 'original', replacement: 'edited' }] })
    renameSync(path(dir), path(`${dir}-old`))
    mkdirSync(dest)
    writeFileSync(join(dest, 'file.txt'), original)
    symlinkSync(dest, path(dir), 'junction')
    put('settings.json', JSON.stringify({ limit: 40, dir }))
    const rejected = await apply({ candidate_id }, true)
    assert.equal(rejected.effects, 'none')
    assert.equal(rejected.preverify.status, 'stale', rejected.message)
    assert.deepEqual(rejected.preverify.changed.toSorted(), [target, 'settings.json'].sort())
    assert.equal(read(target), original)
    assert.equal(read(`${dir}-old/file.txt`), original)
  }
})

test('preverify distinguishes introduced, coexisting and fixed failures before any write', options, async t => {
  const { apply, request, check, read, preview } = await fixture(t)
  const oldFailure = "test('existing defect', () => assert.equal(read('subject.txt'), 'edited\\n'))"
  const newFailure = "test('new defect', () => assert.equal(read('subject.txt'), 'original\\n'))"
  const persistent = "test('persistent defect', () => assert.fail('broken in both'))"
  check(newFailure)
  const introduced = await apply(request(), true)
  assert.equal(introduced.preverify.comparison, 'new_failure')
  assert.equal(introduced.preverify.baseline.failed, 0)
  assert.equal(introduced.preverify.candidate.failed, 1)
  check([persistent, oldFailure, newFailure].join('\n'))
  const both = await apply(request(), true)
  assert.equal(both.preverify.comparison, 'both_failed')
  assert.equal(both.preverify.baseline.failed, 2)
  assert.equal(both.preverify.candidate.failed, 2)
  assert.match(both.preverify.baseline.summary, /existing defect/)
  assert.match(both.preverify.candidate.summary, /new defect/)
  assert.match(both.message, /existing defect/)
  assert.match(both.message, /new defect/)
  check(oldFailure)
  const repair = await preview({}, 'fixed')
  assert.match(repair.message, /existing defect/)
  assert.equal(read(), original)
  await apply({ candidate_id: repair.candidate_id })
  assert.equal(read(), edited)
})

test('preverify rejects missing evidence and changed test identities despite successful exits', options, async t => {
  const { check, request, apply, read } = await fixture(t)
  for (const [source, status] of [
    ['', 'zero_tests'],
    ["test.skip('omitted', () => {})", 'zero_tests'],
    ['process.exit(0)', 'incomplete'],
  ]) {
    check(source)
    const failed = await apply(request(), true)
    assert.equal(failed.preverify.baseline.status, status, failed.message)
    assert.equal(failed.preverify.candidate.status, 'unavailable')
    assert.equal(failed.preverify.baseline.skipped, source.includes('test.skip') ? 1 : 0)
    assert.equal(failed.preverify.files.length, inputs.length + 1)
    for (const file of failed.preverify.files) {
      assert.equal(file.before, digest(read(file.path)))
      assert.ok(!('after' in file))
    }
  }
  check("if (read('subject.txt').startsWith('original')) test('baseline only', () => {})")
  const omitted = await apply(request(), true)
  assert.equal(omitted.preverify.baseline.status, 'passed')
  assert.equal(omitted.preverify.candidate.status, 'zero_tests')
  for (const source of [
    "test(read('subject.txt').trim(), () => {})",
    "test('same', () => {})\nif (read('subject.txt').startsWith('edited')) test.skip('extra', () => {})",
  ]) {
    check(source)
    const { preverify: proof } = await apply(request(), true)
    assert.equal(proof.status, 'incomplete')
    assert.notEqual(proof.baseline.tests_sha256, proof.candidate.tests_sha256)
  }
  assert.equal(read(), original)
})

test('preverify leaves only baseline evidence when the combined candidate is too large', options, async t => {
  const { apply, put, path, request } = await fixture(t)
  put('large.txt', Buffer.alloc(8 * 1024 * 1024 - 4096, 65))
  const denied = await apply(request({
    edits: [{ path: 'added.txt', create: 'x'.repeat(8192) }],
    preverify: { ...preverify, inputs: [...inputs, 'subject.txt', 'large.txt'] },
  }), true)
  assert.match(denied.message, /candidate images exceed 16 MiB/)
  assert.equal(denied.preverify.baseline.status, 'passed')
  assert.equal(denied.preverify.candidate.status, 'unavailable')
  assert.equal(denied.preverify.files.length, 5)
  assert.equal(existsSync(path('added.txt')), false)
  for (const entry of denied.preverify.files) {
    assert.equal(entry.size, entry.path === 'added.txt' ? 0 : statSync(path(entry.path)).size)
    assert.ok(!('after' in entry))
  }
})

test('candidate detects same-length same-mtime target and dependency changes, and a competing commit', options, async t => {
  const { read, put, path, preview, apply } = await fixture(t)
  const stale = async (candidate_id, file) => {
    const denied = await apply({ candidate_id }, true)
    assert.equal(denied.preverify.status, 'stale', denied.message)
    assert.ok(denied.message.includes(file), denied.message)
  }
  for (const file of ['settings.json', 'subject.txt']) {
    const before = read(file)
    const external = before.replace('original', 'external').replace('40', '41')
    assert.notEqual(before, external)
    assert.equal(Buffer.byteLength(before), Buffer.byteLength(external))
    const fixed = new Date('2025-01-01T00:00:00Z')
    utimesSync(path(file), fixed, fixed)
    const { candidate_id } = await preview()
    put(file, external)
    utimesSync(path(file), fixed, fixed)
    assert.equal(statSync(path(file)).mtimeMs, fixed.getTime())
    await stale(candidate_id, file)
    assert.equal(read(file), external)
    if (file !== 'subject.txt') assert.equal(read(), original)
    put(file, before)
  }
  const missing = await preview()
  put('.gitignore', 'settings.json\ncheck.mjs\n')
  const refused = await apply({ candidate_id: missing.candidate_id }, true)
  assert.equal(refused.preverify.status, 'stale')
  assert.deepEqual(refused.preverify.changed.sort(), [...inputs].sort())
  put('.gitignore', '')
  const granted = await preview()
  put('.gitignore', 'settings.json\n')
  await stale(granted.candidate_id, 'settings.json')
  assert.equal(read(), original)
  put('.gitignore', '')
  const winner = await preview()
  const other = await preview({ edits: [{ path: 'subject.txt', target: 'original', replacement: 'other' }] })
  assert.notEqual(winner.candidate_id, other.candidate_id)
  await apply({ candidate_id: winner.candidate_id })
  await stale(other.candidate_id, 'subject.txt')
  assert.equal(read(), edited)
})

test('preverify keeps absence and empty bytes distinct across rename, delete, create and rollback', options, async t => {
  const { path, read, put, check, preview, apply, rollback } = await fixture(t)
  put('obsolete.txt', 'remove me')
  check([
    "test('consistent layout', () => {",
    "  const moved = existsSync('moved.txt')",
    "  assert.equal(existsSync('subject.txt'), !moved)",
    "  assert.equal(existsSync('obsolete.txt'), !moved)",
    "  assert.equal(existsSync('empty.txt'), moved)",
    "  if (moved) assert.equal(read('empty.txt'), '')",
    "  assert.equal(read(moved ? 'moved.txt' : 'subject.txt'), 'original\\n')",
    '})',
  ].join('\n'))
  const edits = [
    { path: 'subject.txt', rename_to: 'moved.txt' },
    { path: 'obsolete.txt', delete: true },
    { path: 'empty.txt', create: '' },
  ]
  const plan = await preview({ edits, show_diff: true, auto_mark: true })
  const file = name => plan.preverify.files.find(f => f.path === name)
  assert.equal(file('empty.txt').before, '')
  assert.equal(file('empty.txt').after, digest(''))
  for (const name of ['subject.txt', 'obsolete.txt']) assert.equal(file(name).after, '')
  assert.equal(file('moved.txt').after, digest(original))
  assert.equal(file('obsolete.txt').before, digest('remove me'))
  const unchanged = () => {
    assert.equal(read(), original)
    assert.equal(read('obsolete.txt'), 'remove me')
    for (const name of ['empty.txt', 'moved.txt']) assert.ok(!existsSync(path(name)))
  }
  unchanged()
  const committed = await apply({ candidate_id: plan.candidate_id })
  assert.doesNotMatch(committed.message, /binary or symlink deleted/)
  assert.match(committed.message, /auto_mark/)
  assert.equal(read('empty.txt'), '')
  assert.equal(read('moved.txt'), original)
  for (const name of ['subject.txt', 'obsolete.txt']) assert.ok(!existsSync(path(name)))
  await rollback()
  unchanged()
})

test('preverify preserves BOM and CRLF through gofmt, publication and rollback', options, async t => {
  const { read, put, check, preview, apply, rollback } = await fixture(t)
  const before = '\uFEFFpackage sample\r\n\r\nfunc sum( )int{return 1+2}\r\n'
  const after = '\uFEFFpackage sample\r\n\r\nfunc sum() int { return 2 + 3 }\r\n'
  put('sample.go', before)
  check("test('Go bytes', () => assert.ok(" + JSON.stringify([before, after]) + ".includes(read('sample.go'))))")
  const plan = await preview({
    format: true, preview_format: true,
    edits: [{ path: 'sample.go', target: '1+2', replacement: '2+3' }],
  })
  assert.equal(plan.preverify.files.find(f => f.path === 'sample.go').after, digest(after))
  assert.equal(read('sample.go'), before)
  await apply({ candidate_id: plan.candidate_id })
  assert.equal(read('sample.go'), after)
  await rollback()
  assert.equal(read('sample.go'), before)
})

test('preverify binds the explicit rustfmt config and verifies formatted bytes', options, async t => {
  const { path, put, check, request, read, apply, preview, rollback } = await fixture(t)
  const source = 'fmt/sample.rs', config = 'fmt/rustfmt.toml'
  const before = 'async fn value( )->u32{1+2}\n'
  const after = 'async fn value() -> u32 {\n\t2 + 3\n}\n'
  const style = '\uFEFFedition = "2021"\nhard_tabs = true\nnewline_style = "Unix"\n'
  mkdirSync(path('fmt'))
  put(source, before)
  put(config, style)
  put('fmt/.rustfmt.toml', style.replace('true', 'false'))
  put('rustfmt.toml', style.replace('true', 'false'))
  check("test('formatted bytes', () => assert.ok(" + JSON.stringify([before, after]) + ".includes(read('fmt/sample.rs'))))")
  const edit = {
    format: true, preview_format: true,
    edits: [{ path: source, target: '1+2', replacement: '2+3' }],
  }
  for (const extra of [[], ['fmt/.rustfmt.toml'], ['rustfmt.toml']]) {
    const denied = await apply(request({ ...edit, preverify: { ...preverify, inputs: [...inputs, ...extra] } }), true)
    assert.match(denied.message, /rustfmt\.toml/)
  }
  const full = { ...edit, preverify: { ...preverify, inputs: [...inputs, config] } }
  put(config, 'hard_tabs = true\n')
  const noEdition = await apply(request(full), true)
  assert.match(noEdition.message, /explicit Rust edition/)
  assert.equal(noEdition.preverify.baseline.status, 'unavailable')
  put(config, style)
  const invalid = await apply(request({ ...full, edits: [...edit.edits, { path: config, delete: true }] }), true)
  assert.match(invalid.message, /fmt\/rustfmt\.toml/)
  assert.equal(read(config), style)
  const first = await preview(full)
  put(config, style.replace('true', 'false'))
  const stale = await apply({ candidate_id: first.candidate_id }, true)
  assert.equal(stale.preverify.status, 'stale')
  assert.equal(read(source), before)
  put(config, style)
  const next = await preview(full)
  assert.equal(next.preverify.files.find(f => f.path === source).after, digest(after))
  await apply({ candidate_id: next.candidate_id })
  assert.equal(read(source), after)
  await rollback()
  assert.equal(read(source), before)
})

test('preverify rechecks declared inputs after both private runs and before issuing an id', options, async t => {
  const { root, scratch, check, put, read, request, apply } = await fixture(t)
  check([
    "test('frozen config', async () => {",
    "  if (read('subject.txt').startsWith('original')) await new Promise(resolve => setTimeout(resolve, 500))",
    "  assert.equal(JSON.parse(read('settings.json')).limit, 40)",
    '})',
  ].join('\n'))
  const external = '{"limit":41}\r\n'
  const change = async () => {
    await until(() => scratch().some(name => existsSync(join(root, name, 'settings.json'))),
      5000, 'expected a private copy of the original settings')
    put('settings.json', external)
  }
  const [result] = await Promise.all([apply(request(), true), change()])
  const proof = result.preverify
  assert.equal(proof.baseline.status, 'passed', result.message)
  assert.equal(proof.candidate.status, 'passed', result.message)
  assert.equal(proof.status, 'stale', result.message)
  assert.deepEqual(proof.changed, ['settings.json'])
  assert.equal(read('settings.json'), external)
  assert.equal(read(), original)
})

test('preverify cleans up private copies on timeout and real MCP cancellation', options, async t => {
  const { client, root, scratch, check, request, read, apply } = await fixture(t)
  check("test('slow', () => new Promise(resolve => setTimeout(resolve, 30000)))")
  const timed = await apply(request({ preverify: { ...preverify, timeout_ms: 1000 } }), true)
  assert.equal(timed.preverify.baseline.status, 'timed_out', timed.message)
  const requestId = client.nextId
  const cancel = async () => {
    await until(() => scratch().some(name => existsSync(join(root, name, 'check.mjs'))),
      5000, 'verification file never appeared in private storage')
    await delay(150)
    const start = performance.now()
    await client.notify('notifications/cancelled', { requestId, reason: 'stop preverification' })
    return start
  }
  const [cancelled, start] = await Promise.all([apply(request(), true), cancel()])
  assert.match(cancelled.message, /cancel/i)
  assert.ok(performance.now() - start < 7000, 'cancellation waited for the ten-second timeout')
  assert.ok((await client.listTools()).tools.length > 0)
  assert.equal(read(), original)
})
