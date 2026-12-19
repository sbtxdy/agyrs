import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync, statSync, symlinkSync, utimesSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import test from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
import { fileURLToPath } from 'node:url'
import { scoreDiagnostics, summarizeDiagnostics } from './phase1-diagnostics.mjs'
import { findDeclarationLine, scoreRanking, summarizeRanking } from './phase1-ranking.mjs'
import { buildIsolatedEnv } from './sandbox-env.mjs'
import { NativeStdioMcpClient, toolText } from './shell-blackbox/client.mjs'

const root = fileURLToPath(new URL('../', import.meta.url))
const executable = resolve(process.env.AGYRS_UNIFIED_BIN || join(root, 'target/release/agyrs.exe'))
assert.ok(existsSync(executable), `Build the worktree binary or set AGYRS_UNIFIED_BIN: ${executable}`)
const defaultBudget = 9800

function scratch(parent) {
  const base = realpathSync.native(parent)
  const path = mkdtempSync(join(base, 'agyrs-contract-'))
  return {
    path,
    remove() {
      assert.equal(realpathSync.native(path), path)
      rmSync(path, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
    },
  }
}

async function workspace(context, { wireLimit = defaultBudget, layout } = {}) {
  const state = scratch(tmpdir())
  const files = layout ? scratch(join(root, 'target')) : state
  let client
  context.after(async () => {
    try { await client?.close() } finally {
      if (files !== state) files.remove()
      state.remove()
    }
  })
  const cwd = join(files.path, layout ?? 'project')
  if (layout === 'junction') {
    const target = join(files.path, 'tests', '.project')
    mkdirSync(target, { recursive: true })
    symlinkSync(target, cwd, 'junction')
  } else {
    mkdirSync(cwd, { recursive: true })
  }
  if (layout) mkdirSync(join(cwd, '.git'))
  const env = buildIsolatedEnv(state.path, {
    AGYRS_HOST_PROFILE: null,
    AGYRS_MAX_INLINE_BYTES: String(wireLimit), AGYRS_LSP_DISABLE: '1', AGYRS_HOT_RELOAD: '0',
    AGYRS_INDEX_DISK_CACHE: '1',
  })
  async function restart() {
    await client?.close()
    client = new NativeStdioMcpClient({ name: 'workflow-contracts', version: '1' }, { timeoutMs: 15000 })
    await client.connect({ command: executable, args: ['mcp', '--workspace', cwd], cwd, env })
  }
  await restart()

  async function callResult(name, args, expectError = false) {
    const id = client.nextId
    const result = await client.callTool({ name, arguments: args })
    const text = toolText(result)
    assert.equal(Boolean(result.isError), expectError, `${name}: ${text}`)
    const bytes = Buffer.byteLength(JSON.stringify({ jsonrpc: '2.0', id, result }))
    assert.ok(bytes <= wireLimit, `${name}: ${bytes} bytes on the wire`)
    if (!expectError && args.max_chars != null) {
      assert.ok([...text].length <= args.max_chars, `${name}: exceeded ${args.max_chars} characters`)
    }
    return result
  }

  async function call(...args) {
    return toolText(await callResult(...args))
  }

  function cli(args, expectedStatus = 0, input) {
    const result = spawnSync(executable, args, { cwd, env, input, encoding: 'utf8', windowsHide: true, timeout: 15000 })
    assert.ifError(result.error)
    assert.equal(result.status, expectedStatus, `${args.join(' ')}: ${result.stderr || result.stdout}`)
    return (expectedStatus ? result.stderr : result.stdout).trimEnd()
  }

  return { get client() { return client }, cwd, env, call, callResult, cli, restart }
}

test('ZIP overwrite preserving size and mtime survives MCP restarts, search and rejected edits', async context => {
  const project = await workspace(context, { layout: 'zip' })
  const { cwd, env, call, restart } = project
  const path = 'config.ini'
  const target = join(cwd, path)
  const slices = { slices: [{ path, start_line: 1, end_line: 4 }] }
  const search = () => call('batch_search', { queries: [{ type: 'text', pattern: 'timeout=' }] })
  function extract(value) {
    const run = spawnSync('pwsh', ['-NoProfile', '-Command', `
      $ErrorActionPreference = 'Stop'
      $archive = [IO.Compression.ZipFile]::Open($env:TEST_ARCHIVE, 'Create')
      try {
        $entry = $archive.CreateEntry('config.ini')
        $entry.LastWriteTime = [datetimeoffset]'2024-01-02T12:00:00+00:00'
        $stream = $entry.Open()
        try { $stream.Write([Text.Encoding]::UTF8.GetBytes($env:TEST_SOURCE)) } finally { $stream.Dispose() }
      } finally { $archive.Dispose() }
      [IO.Compression.ZipFile]::ExtractToDirectory($env:TEST_ARCHIVE, $pwd.Path, $true)
    `], { cwd, windowsHide: true, encoding: 'utf8', env: { ...env,
      TEST_ARCHIVE: join(env.AGYRS_PLUGIN_DATA, `${value}.zip`),
      TEST_SOURCE: `[primary]\ntimeout=${value}\n[secondary]\ntimeout=30\n` } })
    assert.ifError(run.error)
    assert.equal(run.status, 0, run.stderr)
    return statSync(target, { bigint: true })
  }
  mkdirSync(env.AGYRS_PLUGIN_DATA, { recursive: true })
  const before = extract(30)
  const expected_rev = /\[rev:([a-f0-9]{12})/.exec(await call('read_slices', slices))[1]
  assert.match(await search(), /timeout=30/)
  const cache = join(env.AGYRS_PLUGIN_DATA, 'index-cache')
  const saved = () => existsSync(cache) && readdirSync(cache).some(name => name.endsWith('.v2.bin'))
  for (let i = 0; i < 100 && !saved(); i++) await delay(20)
  assert.ok(saved())
  await project.client.close()
  const cacheFile = join(cache, readdirSync(cache).find(name => name.endsWith('.v2.bin')))
  const index = readFileSync(cacheFile)
  assert.equal(index.subarray(0, 8).toString(), 'AGYIC002')
  const firstPathLength = index.readUInt32LE(12)
  assert.notEqual(index.readBigUInt64LE(16 + firstPathLength + 8 + 16 + 16), 0n)
  utimesSync(cacheFile, 1600000000, 1600000000)
  await restart()
  assert.match(await search(), /timeout=30/)
  await project.client.close()
  assert.equal(statSync(cacheFile).mtimeMs, 1600000000000, 'unchanged cold load must reuse the persistent index')
  const after = extract(45)
  assert.equal(after.size, before.size)
  assert.equal(after.mtimeNs, before.mtimeNs)
  const current = readFileSync(target)
  await restart()
  assert.match(await call('read_slices', slices), /2:timeout=45/)
  assert.match(await search(), /timeout=45/)
  const edits = [{ path, expected_rev, patch: '@@ [primary]\n-timeout=30\n+timeout=60\n' }]
  for (const strict_rev of [true, false]) {
    await call('apply_edits', { edits, strict_rev }, true)
    assert.deepEqual(readFileSync(target), current)
    assert.match(await call('read_slices', slices), /2:timeout=45/)
  }
  await restart()
  assert.match(await search(), /timeout=45/)
  assert.match(await call('read_slices', slices), /2:timeout=45/)
})

for (const [encoding, budget] of [[undefined, defaultBudget], ['utf-16le', 1500], ['gb18030', 1100]]) {
  test(`read_slices replays bounded ${encoding ?? 'utf-8'} pages and preserves complete spills`, async context => {
    const { call, cwd, env } = await workspace(context)
    const path = '分页.txt'
    const lines = Array.from({ length: 144 }, (_, index) => `中文 ${index + 1}\t"C:\\src\\app" ${'\\"'.repeat(13)}`)
    const source = lines.join('\r\n')
    const bytes = encoding === 'gb18030'
      ? Buffer.from(source.replaceAll('中文', '\xd6\xd0\xce\xc4'), 'latin1')
      : Buffer.from(source, encoding === 'utf-16le' ? 'utf16le' : 'utf8')
    writeFileSync(join(cwd, path), bytes)
    const expected = lines.map((line, index) => `${index + 1}:${line}`).slice(2, -2)
    const end = lines.length - 2
    let request = { encoding, slices: [{ path, start_line: 3, end_line: end }] }
    let pages = 0
    let offset = 0
    while (offset < expected.length) {
      const body = await call('read_slices', { ...request, max_chars: budget })
      const rows = body.match(/^\d+:.*$/gm) ?? []
      assert.ok(rows.length > 0, `no progress: ${body}`)
      assert.deepEqual(rows, expected.slice(offset, offset + rows.length))
      pages++
      if (offset + rows.length === expected.length) {
        assert.doesNotMatch(body, /\[resume (slice|request):/)
        break
      }
      const spill = body.match(/\[full output spilled \([^)]+\): (.+) — read_slices by line range\]$/u)?.[1]
      assert.ok(spill, body.slice(-450))
      assert.equal(dirname(dirname(realpathSync.native(spill))), realpathSync.native(join(env.AGYRS_PLUGIN_DATA, 'results')))
      assert.deepEqual(readFileSync(spill, 'utf8').match(/^\d+:.*$/gm), expected.slice(offset))
      offset += rows.length
      const hint = body.match(/\[resume (slice|request): (\{.*\})\]$/m)
      assert.ok(hint, body.slice(-450))
      const payload = JSON.parse(hint[2])
      request = hint[1] === 'slice' ? { slices: [payload] } : payload
      assert.equal(request.encoding, encoding)
      assert.equal(request.slices.length, 1)
      assert.equal(request.slices[0].start_line, offset + 3)
      assert.equal(request.slices[0].end_line, end)
    }
    assert.ok(pages > 1, 'fixture must exercise continuation')
  })
}

test('read CLI and MCP agree on the documented minimum character budget', async context => {
  const { client, cwd, call, cli } = await workspace(context)
  const { tools } = await client.listTools()
  const limit = tools.find(tool => tool.name === 'read_slices').inputSchema.properties.max_chars
  assert.equal(limit.minimum, 64)
  assert.equal(limit.maximum, defaultBudget)
  assert.match(cli(['read', '--help']), /--max-chars .*minimum: 64\b/)
  writeFileSync(join(cwd, 'a.txt'), 'ok\n')
  const slices = [{ path: 'a.txt' }]
  for (const budget of [limit.minimum, limit.maximum]) {
    assert.match(await call('read_slices', { slices, max_chars: budget }), /1:ok/)
    assert.match(cli(['read', 'a.txt', '--no-ipc', '--max-chars', String(budget)]), /1:ok/)
  }
  assert.match(await call('read_slices', { slices, max_chars: 63 }, true), /max_chars.*64/)
  assert.match(cli(['read', 'a.txt', '--no-ipc', '--max-chars', '63'], 2), /max_chars.*64/)
})

test('semantic CLI rejects misplaced flags and invalid budgets as usage errors', async context => {
  const { cli } = await workspace(context)
  for (const command of ['inspect', 'trace', 'code-actions']) {
    assert.match(cli([command, '--max-chars', '63'], 2), /max_chars.*64/)
  }
  assert.match(cli(['inspect', '--dry-run'], 2), /dry-run/)
  assert.match(cli(['code-actions', '--warmup'], 2), /warmup/)
  assert.match(cli(['code-actions', '--session-id', 'dev', '--max-chars', '63'], 2), /max_chars.*64/)
})

test('history diagnostics count one local search, keep file and symbol ranks distinct, and reject drift', () => {
  const targets = [{ path: 'syntax.rs', symbol: 'normalize', declarationLine: 2, lines: ['// example', 'fn normalize() {}'] }]
  const text = 'Task context [view_rev:abc]\n## Implementation\nother.rs:1  x\nsyntax.rs:1  // example'
  const coverage = { complete: true, scan_complete: true, results_omitted: false }
  const ranking = scoreRanking(text, coverage, targets)
  assert.equal(ranking.rank, null)
  const runs = ['cold', 'warm'].map(temperature => ({
    temperature, viewRev: 'abc', scanComplete: true, resultsOmitted: false, ...ranking,
  }))
  const stagesNs = { parse: 1, setup: 1, walk: 1, lookup: 1, collect: 1, score: 1, rerank: 1, evidence: 1, finish: 1 }
  const counts = { walk: 2, lookup: 0, collect: 2, score: 3, rerank: 2 }
  const records = runs.map(({ temperature }) => 'AGYRS_PROFILE ' + JSON.stringify({
    temperature, text, coverage, stagesNs, counts, totalNs: 9,
  }))
  const local = { buildNs: 1200000, queryNs: 60000, direct: [], related: ['syntax.rs'] }
  const stdout = 'test task_context::profile_tests::profile_query ... ' + records.join('\n') + '\nAGYRS_LOCAL ' + JSON.stringify(local)
  const diagnostics = scoreDiagnostics(stdout, runs, targets)
  assert.deepEqual(diagnostics.fileRanks, { taskContext: 2, direct: null, related: 1 })
  const { holdout } = summarizeDiagnostics([{ group: 'holdout', diagnostics }])
  assert.equal(holdout.fixtures, 1)
  assert.equal(holdout.build.medianMs, 1.2)
  assert.equal(holdout.fileRanking.taskContext.mrrAt3, 0.5)
  assert.equal(holdout.fileRanking.related.hitAt1, 1)
  assert.equal(holdout.cold.callers, undefined)
  assert.equal(holdout.relatedOnly, 0)
  assert.throws(() => scoreDiagnostics(stdout.replace('"totalNs":9', '"totalNs":8'), runs, targets))
  assert.throws(() => scoreDiagnostics(stdout.replace('syntax.rs:1', 'other.rs:1'), runs, targets), /disagree/)
  assert.throws(() => scoreDiagnostics(stdout.replace('AGYRS_PROFILE', 'missing'), runs, targets))
})

test('history ranking counts only the first relevant implementation within three positions', () => {
  const targets = [
    { path: 'src/a.rs', lines: ['fn a() {}'] },
    { path: 'src/b.rs', lines: ['fn b() {}'] },
  ]
  const score = (...rows) => scoreRanking([
    '## Implementation', ...rows, '## Possible callers', 'src/a.rs:1  caller -> a',
    '## Related tests', 'src/b.rs:1  fn test_b() {}',
  ].join('\r\n'), {}, targets)
  const hit = '[weak match; missing: 语法检查] src/b.rs:1  b (L1)  fn b() {}'
  const decoy = 'run.ps1:4  Invoke-Tool [co-occurrence: src/a.rs:1]'
  const rows = [score(hit, 'src/a.rs:1  a'), score(decoy, hit), score(decoy, decoy, hit), score(decoy, decoy, decoy, hit)]
  assert.deepEqual(rows.map(row => row.rank), [1, 2, 3, null])
  assert.deepEqual(score('(no matches)').missReasons, ['no_implementation'])
  assert.deepEqual(summarizeRanking(rows), {
    hitAt1: 1 / 4, hitAt3: 3 / 4, mrrAt3: (1 + 1 / 2 + 1 / 3) / 4,
    missReasons: { not_in_implementation: 1 },
  })
})

test('history ranking checks source comments and the expected function at that revision', () => {
  const targets = [{
    path: 'src/a.rs', symbol: 'normalize', declarationLine: 2,
    lines: ['  /// comparison', 'fn normalize() {', '    call()', '}', 'fn check() {}'],
  }]
  const score = line => scoreRanking('## Implementation\nsrc/a.rs:' + line, {}, targets)
  assert.deepEqual(score('1  …comparison').missReasons, ['comment'])
  assert.deepEqual(score('5  check (L5)  fn check() {}').missReasons, ['other_symbol'])
  assert.deepEqual(score('3  call()').missReasons, ['unconfirmed_symbol'])
  assert.equal(score('2  fn normalize() {').rank, 1)
  assert.equal(score('3  normalize (L2)  call()').rank, 1)
  assert.throws(() => scoreRanking('## Unknown', { complete: true }, targets), /Implementation/)
  assert.throws(() => score('6  invalid'), /Invalid location/)

  const imports = [{ path: 'src/b.rs', symbol: null, lines: ['use crate::normalize;'] }]
  const ancillary = scoreRanking('## Implementation\nsrc/b.rs:1  use crate::normalize;', {}, imports)
  assert.equal(ancillary.rank, null)
  assert.equal(ancillary.implementation[0].evidence, 'path_only')

  for (const firstLine of ['use std::fmt;', '//! module doc', '']) {
    const linked = [{ path: 'src/ledger.rs', lines: [firstLine, 'fn settle() {}'] }]
    assert.deepEqual(
      scoreRanking('## Implementation\nsrc/ledger.rs:1  src/ledger.rs [co-occurrence: README.md:1]', {}, linked).missReasons,
      ['path_only'],
    )
    assert.equal(
      scoreRanking('## Implementation\nsrc/ledger.rs:2  settle (L2)  settle [co-occurrence: README.md:1]', {}, linked).rank,
      1,
    )
  }

  const mixed = [{
    path: 'src/script.py',
    lines: ['# python comment', '"""doc"""', '-- sql', ' */', '#[inline]', '#![allow(dead_code)]', '*ptr = 1'],
  }]
  for (const lineNo of [1, 2, 3, 4]) {
    assert.deepEqual(
      scoreRanking(`## Implementation\nsrc/script.py:${lineNo}  excerpt`, {}, mixed).missReasons,
      ['comment'],
    )
  }
  for (const lineNo of [5, 6, 7]) {
    assert.equal(scoreRanking(`## Implementation\nsrc/script.py:${lineNo}  excerpt`, {}, mixed).rank, 1)
  }

  assert.equal(findDeclarationLine(['// fn run()', 'pub(super) async fn run<T>(x: T) {}'], 'run'), 2)
  assert.equal(findDeclarationLine(['fn check_v2() {}', 'pub(in crate::a) const unsafe fn check() {}'], 'check'), 2)
  assert.equal(findDeclarationLine(['extern "C" fn bridge() {}'], 'bridge'), 1)
  assert.equal(findDeclarationLine(['function Read-CodexCandidate {'], 'Read-CodexCandidate'), 1)
  assert.equal(findDeclarationLine(['def compute(x):'], 'compute'), 1)
  assert.equal(findDeclarationLine(['func Serve() {}'], 'Serve'), 1)
  assert.equal(findDeclarationLine(['let _ = run(1);', 'fn run_other() {}'], 'run'), 0)
})

test('history ranking keeps scan, budget and local clue evidence independent of rank', () => {
  const targets = [{ path: 'src/a.rs', lines: ['fn a() {}'] }]
  const metadata = { scan_complete: false, results_omitted: true, reasons: ['incomplete_scan', 'output_budget'] }
  for (const clue of ['src/a.rs:1  a', 'src/a.rs (path only)']) {
    const row = scoreRanking('## Implementation\n(no matches)\n## Local clues\n' + clue, metadata, targets)
    assert.equal(row.rank, null)
    assert.deepEqual(row.missReasons, ['incomplete_scan', 'output_budget', 'local_clue'])
  }
  const hit = scoreRanking('## Implementation\nsrc/a.rs:1  a', metadata, targets)
  assert.equal(hit.rank, 1)
  assert.deepEqual(hit.missReasons, [])
})

test('history ranking reads bilingual and literal queries from real task_context reports', async context => {
  const { cwd, client } = await workspace(context)
  const path = 'syntax.rs'
  const lines = [
    'fn check_powershell_syntax(op: &str) -> bool {',
    '    let powershell_ops = ["-cin", "-cnotin"];',
    '    powershell_ops.contains(&op)',
    '}',
  ]
  const targets = [{ path, lines, symbol: 'check_powershell_syntax', declarationLine: 1 }]
  writeFileSync(join(cwd, path), lines.join('\n'))
  writeFileSync(join(cwd, 'offset.rs'), 'fn prev(i: usize) { let _ = i.checked_sub(1); }')
  async function locate(query, max_chars) {
    const result = await client.callTool({ name: 'analyze', arguments: { action: 'task_context', query, max_chars } })
    const text = result.structuredContent?.text ?? result.content.map(item => item.text).join('\n')
    assert.ok(!result.isError, text)
    return scoreRanking(text, result.structuredContent, targets)
  }
  for (const query of [
    '修复 PowerShell -cin -cnotin 语法检查', 'fix PowerShell -cin -cnotin syntax check',
    '-cnotin', 'check_powershell_syntax',
  ]) {
    const row = await locate(query)
    assert.equal(row.rank, 1, query + ' ' + JSON.stringify(row))
  }
  const clue = await locate('修复 PowerShell -cin -cnotin 语法检查 nonexistent_feature')
  assert.equal(clue.rank, null)
  assert.deepEqual(clue.missReasons, ['local_clue'])
  const partial = await locate('check_powershell_syntax', 64)
  assert.deepEqual(partial.missReasons, ['output_budget'])
})

test('task_context distinguishes code evidence from substring candidates before inferring callers', async context => {
  const { cwd, call } = await workspace(context)
  writeFileSync(join(cwd, 'ops.rs'), [
    'fn hint() {',
    '    let remaining = WAIT_BUDGET.checked_sub(started.elapsed());',
    '}',
    'fn build_checkpoint_definition(inline_max_bytes: usize) {}',
    'fn caller() { hint(); build_checkpoint_definition(1); }',
  ].join('\n'))
  const locate = query => call('analyze', { action: 'task_context', query })
  const weak = await locate('remaining budget check')
  assert.match(weak, /\[weak match; missing: check\] ops\.rs:2 /)
  assert.match(weak, /## Possible callers\n\(no matches\)/)
  const unrelated = await locate('check line definition')
  assert.match(unrelated, /## Implementation\n\(no matches\)/)
  assert.match(unrelated, /## Possible callers\n\(no matches\)/)
})

test('semantic_refs fallback reports the references left after character and result limits', async context => {
  const { cwd, callResult } = await workspace(context)
  const usage = 'marker("' + '界'.repeat(56) + '")\n'
  writeFileSync(join(cwd, 'refs.ts'), 'function marker() {}\n' + usage.repeat(2))
  const refs = (max_chars, max_results) => callResult('analyze', { action: 'semantic_refs', symbol: 'marker', max_chars, max_results })
  const full = toolText(await refs())
  const size = [...full].length
  for (const [limit, cap, visible, reasons] of [
    [size, undefined, 2, []],
    [size - 1, undefined, 1, ['output_budget']],
    [256, undefined, 0, ['output_budget']],
    [size, 1, 1, ['max_results']],
    [256, 1, 0, ['max_results', 'output_budget']],
  ]) {
    const result = await refs(limit, cap)
    const text = toolText(result)
    const data = result.structuredContent
    assert.match(text, /fallback: tree-sitter symbol_refs/)
    assert.equal(text.startsWith('[partial] '), !data.complete, text)
    assert.equal(text.match(/^- refs\.ts:\d+  marker\(.*\) /gm)?.length ?? 0, visible, text)
    assert.equal(data.scan_complete, true)
    assert.equal(data.complete, visible === 2, text)
    assert.equal(data.results_omitted, visible < 2)
    assert.equal(data.remaining, visible === 2 ? 0 : null)
    assert.deepEqual(data.reasons, reasons)
  }
})

test('semantic_refs fallback accounts for the final JSON envelope on a 1 KiB host', async context => {
  const { cwd, callResult } = await workspace(context, { wireLimit: 1024 })
  writeFileSync(join(cwd, 'refs.ts'), 'function marker() {}\n' + 'marker("abcdefghijklmnop")\n'.repeat(10))
  const result = await callResult('analyze', { action: 'semantic_refs', symbol: 'marker' })
  const data = result.structuredContent
  assert.ok((toolText(result).match(/^- refs\.ts:\d+  marker/gm)?.length ?? 0) < 10)
  assert.equal(data.scan_complete, true)
  assert.equal(data.complete, false, toolText(result))
  assert.equal(data.results_omitted, true)
  assert.equal(data.remaining, null)
  assert.deepEqual(data.reasons, ['output_budget'])
})

test('semantic_refs keeps the wire truncation notice within the Unicode character limit', async context => {
  const { cwd, callResult } = await workspace(context, { wireLimit: 1024 })
  writeFileSync(join(cwd, 'refs.ts'), 'function marker() {}\nmarker("' + '🚀'.repeat(110) + '")\n')
  const result = await callResult('analyze', { action: 'semantic_refs', symbol: 'marker', max_chars: 391 })
  assert.equal(result.structuredContent.complete, false)
  assert.deepEqual(result.structuredContent.reasons, ['output_budget'])
  assert.match(toolText(result), /^\[partial\] \[static\] \[fallback:/)
})

test('semantic_refs fallback marks already-truncated static reports as partial even with slack', async context => {
  const { cwd, callResult } = await workspace(context)
  writeFileSync(join(cwd, 'refs.ts'), 'function marker() {}\n' + ('marker("' + 'x'.repeat(70) + '")\n').repeat(10))
  const result = await callResult('analyze', { action: 'semantic_refs', symbol: 'marker', max_chars: 300 })
  const text = toolText(result)
  assert.equal(result.structuredContent.complete, false)
  assert.deepEqual(result.structuredContent.reasons, ['output_budget'])
  assert.match(text, /^\[partial\] \[static\] \[fallback:/)
})

test('standalone analysis CLI honors explicit ceilings below the default rendering budget', async context => {
  const { cwd, env, cli } = await workspace(context)
  const git = spawnSync('git', ['init', '--quiet', '--template='], { cwd, env, windowsHide: true })
  assert.ifError(git.error)
  assert.equal(git.status, 0, git.stderr.toString())
  writeFileSync(join(cwd, 'refs.ts'), 'export function marker() {}\n' + 'marker()\n'.repeat(12))
  mkdirSync(join(cwd, 'empty'))
  const commands = [
    ['refs', 'marker'], ['analyze', 'symbol_refs', '--symbol', 'marker'],
    ['dep-graph', 'refs.ts'], ['repo-map'], ['diff-impact'],
  ]
  for (const args of commands) {
    await context.test(args.join(' '), () => {
      const output = cli([...args, '--max-chars', '64', '--no-ipc'])
      assert.ok(output.length && [...output].length <= 64, output)
    })
  }
  await context.test('dep-graph empty', () => {
    const empty = cli(['dep-graph', 'empty', '--max-chars', '8', '--no-ipc'])
    assert.ok(empty.length && [...empty].length <= 8, empty)
  })
  await context.test('JSON max_chars accepts a numeric string and rejects zero', () => {
    const refs = max_chars => cli(['analyze', '--no-ipc', '--json-stdin'], 0, JSON.stringify({
      action: 'symbol_refs', symbol: 'marker', max_chars,
    }))
    assert.equal(refs('64'), refs(64))
    const zero = cli(['analyze', '--no-ipc', '--json-stdin'], 1, JSON.stringify({
      action: 'dep_graph', paths: ['empty'], max_chars: 0,
    }))
    assert.match(zero, /max_chars/)
  })
})

test('analysis defaults and bounds match real CLI, MCP, help and skill examples', async context => {
  const wireLimit = 65536
  const { client, cwd, call, cli } = await workspace(context, { wireLimit })
  const { tools } = await client.listTools()
  const { max_chars: chars, max_results: results } = tools.find(tool => tool.name === 'analyze').inputSchema.properties
  assert.deepEqual([chars.minimum, chars.maximum], [64, wireLimit])
  assert.deepEqual([results.minimum, results.maximum], [1, 200])
  const skill = readFileSync(join(root, 'skills/agyrs-code-intel/SKILL.md'), 'utf8')
  assert.match(skill, /`agyrs diagnostics .*--max-chars/)
  assert.match(skill, /`agyrs semantic-refs --symbol .*--scope/)
  assert.match(skill, /--max-chars`?\s*\(64[–-]200000\).*default to 60 results/)
  assert.match(cli(['analyze', '--help']), /--max-results .*symbol_refs: 40, semantic_refs\/diagnostics: 60/)

  writeFileSync(join(cwd, 'refs.ts'), 'function marker() {}\n' + 'marker()\n'.repeat(201))
  writeFileSync(join(cwd, 'bad.ts'), Array.from({ length: 201 }, (_, index) => `let value${index} = ;\n`).join(''))
  const references = /^- refs\.ts:\d+\s+marker\(\)/gm
  assert.equal((await call('analyze', { action: 'symbol_refs', symbol: 'marker' })).match(references)?.length, 40)
  for (const [command, args, params, hit] of [
    ['semantic-refs', ['--symbol', 'marker', '--scope', '.'], { action: 'semantic_refs', symbol: 'marker', paths: ['.'] }, references],
    ['diagnostics', ['bad.ts'], { action: 'diagnostics', paths: ['bad.ts'] }, /\[error syntax\]/g],
  ]) {
    const help = cli([command, '--help'])
    assert.match(help, /--max-chars .*64\.\.=200000/)
    assert.match(help, /--max-results .*1\.\.=200, default: 60/)
    const base = [command, '--no-ipc', ...args]
    for (const [limit, expected] of [[undefined, 60], [results.minimum, 1], [results.maximum, 200]]) {
      const flags = limit == null ? [] : ['--max-results', String(limit)]
      const output = cli([...base, ...flags])
      const body = await call('analyze', { ...params, max_results: limit })
      assert.equal(output.match(hit)?.length, expected, `${command} CLI max_results=${limit}`)
      assert.equal(body.match(hit)?.length, expected, `${command} MCP max_results=${limit}`)
    }
    for (const budget of [chars.minimum, 200000]) {
      const output = cli([...base, '--max-chars', String(budget)])
      const body = await call('analyze', { ...params, max_chars: Math.min(budget, chars.maximum) })
      assert.ok(output.length && [...output].length <= budget && body.length, `${command} max_chars=${budget}`)
    }
    for (const [field, value] of [['max_chars', 63], ['max_chars', 200001], ['max_results', 0], ['max_results', 201]]) {
      const flag = field.replace('_', '-')
      assert.match(cli([...base, `--${flag}`, String(value)], 2), new RegExp(`${field}|${flag}`))
      assert.match(await call('analyze', { ...params, [field]: value }, true), new RegExp(field))
    }
  }
})

test('warm trace follows a same-size, same-mtime re-export change after a scoped search', async context => {
  const { cwd, call, cli } = await workspace(context, { layout: 'project' })
  mkdirSync(join(cwd, 'ui'))
  writeFileSync(join(cwd, 'app.ts'), "import { run } from './ui';\nfunction render() { run(); }\n")
  for (const name of ['one', 'two']) {
    writeFileSync(join(cwd, `ui/${name}.ts`), 'export function run() {}\n')
  }
  const barrel = join(cwd, 'ui/index.ts')
  function forward(name) {
    writeFileSync(barrel, `export { run } from './${name}';\n`)
    utimesSync(barrel, 1600000000, 1600000000)
    return statSync(barrel, { bigint: true })
  }
  const before = forward('one')
  const search = await call('batch_search', { queries: [{ type: 'text', path: 'ui', pattern: 'run' }] })
  assert.match(search, /ui\/index\.ts/)
  const trace = () => call('trace', { symbol: 'render' })
  const deps = () => call('analyze', { action: 'dep_graph', paths: ['app.ts'], direction: 'deps', depth: 2 })
  const rdeps = file => call('analyze', { action: 'dep_graph', paths: [file], direction: 'rdeps', depth: 2 })
  const original = await trace()
  assert.match(original, /-> run \(ui\/one\.ts:1\)/)
  assert.equal(await trace(), original)
  assert.match(await deps(), /ui\/one\.ts/)
  assert.doesNotMatch(await rdeps('ui/two.ts'), /ui\/index\.ts/)
  const after = forward('two')
  assert.equal(after.size, before.size)
  assert.equal(after.mtimeNs, before.mtimeNs)
  const updated = await trace()
  assert.match(updated, /-> run \(ui\/two\.ts:1\)/)
  assert.equal(updated, cli(['trace', 'render', '--no-ipc']))
  const updatedDeps = await deps()
  assert.match(updatedDeps, /ui\/two\.ts/)
  assert.doesNotMatch(updatedDeps, /ui\/one\.ts/)
  assert.equal(updatedDeps, cli(['analyze', 'dep_graph', '--path', 'app.ts', '--direction', 'deps', '--depth', '2', '--no-ipc']))
  assert.match(await rdeps('ui/two.ts'), /ui\/index\.ts/)
  assert.doesNotMatch(await rdeps('ui/one.ts'), /ui\/index\.ts/)
  // Direct dep_graph refresh on a same-size, same-mtime edit without calling trace first.
  const back = forward('one')
  assert.equal(back.size, before.size)
  assert.equal(back.mtimeNs, before.mtimeNs)
  const revertedDeps = await deps()
  assert.match(revertedDeps, /ui\/one\.ts/)
  assert.doesNotMatch(revertedDeps, /ui\/two\.ts/)
  assert.match(await rdeps('ui/one.ts'), /ui\/index\.ts/)
  assert.doesNotMatch(await rdeps('ui/two.ts'), /ui\/index\.ts/)
})

test('trace rechecks extended alias configuration after dep_graph warms the resolver', async context => {
  const { cwd, call, cli } = await workspace(context, { layout: 'project' })
  writeFileSync(join(cwd, 'tsconfig.json'), '{"extends":"./base.json"}')
  writeFileSync(join(cwd, 'app.ts'), "import { run } from '@app/api';\nfunction render() { run(); }\n")
  for (const name of ['one', 'two']) {
    mkdirSync(join(cwd, name))
    writeFileSync(join(cwd, name, 'api.ts'), 'export function run() {}\n')
  }
  const config = join(cwd, 'base.json')
  function pointAt(name) {
    writeFileSync(config, JSON.stringify({ compilerOptions: { baseUrl: '.', paths: { '@app/*': [`${name}/*`] } } }))
    utimesSync(config, 1600000000, 1600000000)
  }
  pointAt('one')
  const deps = () => call('analyze', { action: 'dep_graph', paths: ['app.ts'], direction: 'deps' })
  assert.match(await deps(), /one\/api\.ts/)
  assert.match(await call('trace', { symbol: 'render' }), /-> run \(one\/api\.ts:1\)/)
  pointAt('two')
  const updated = await call('trace', { symbol: 'render' })
  assert.match(updated, /-> run \(two\/api\.ts:1\)/)
  assert.equal(updated, cli(['trace', 'render', '--no-ipc']))
  assert.match(await deps(), /two\/api\.ts/)
})

test('Windows scoped searches use the same disk spelling in CLI and resident MCP', async context => {
  const { cwd, call, cli } = await workspace(context, { layout: 'project' })
  mkdirSync(join(cwd, 'src/Lib'), { recursive: true })
  writeFileSync(join(cwd, 'src/Lib/Main.ts'), 'export const marker = 1\n')
  const queries = [
    { type: 'text', pattern: 'marker', path: 'SRC/lib' },
    { type: 'glob', pattern: '*.ts', path: 'sRC/Lib' },
    { type: 'fuzzy', pattern: 'main', path: 'SrC/LIB' },
    { type: 'text', pattern: 'marker', path: 'SRC/lib/main.ts' },
  ]
  const cold = cli(['search', '--no-ipc', '--json-stdin'], 0, JSON.stringify({ queries }))
  const first = await call('batch_search', { queries })
  const warm = await call('batch_search', { queries })
  for (const body of [cold, first, warm]) {
    const sections = body.split(/^## Query /m).slice(1)
    assert.equal(sections.length, queries.length)
    for (const section of sections) assert.match(section, /^src\/Lib\/Main\.ts$/m)
  }
})

for (const layout of ['project', 'tests/.project', 'junction']) {
  test(`Windows ${layout}: outline, search and references follow edits and rollback`, async context => {
    const { cwd, call, env } = await workspace(context, { layout })
    const source = name => `export function ${name}() { return 1 }\nexport const run = ${name}()`
    const path = 'src/Main.ts'
    mkdirSync(join(cwd, 'src'))
    mkdirSync(join(cwd, 'tests'))
    writeFileSync(join(cwd, path), source('cachedAlpha') + '\n')
    writeFileSync(join(cwd, 'tests/other.ts'), 'cachedAlpha()\ncachedBravo()\n')

    async function snapshot(name) {
      const scope = { cwd: `${cwd}\\src\\..` }
      const outline = await call('quick_outline', { ...scope, paths: ['.'] })
      const query = { type: 'text', pattern: 'cached', exclude_tests: true }
      const search = await call('batch_search', { ...scope, queries: [query] })
      const refs = await call('analyze', { ...scope, action: 'symbol_refs', symbol: name, exclude_tests: true })
      assert.match(outline, /^## src\/Main\.ts /m)
      assert.ok(outline.includes(`function: ${name}`), outline)
      assert.match(search, /^src\/Main\.ts$/m)
      assert.ok(search.includes(`export function ${name}()`), search)
      assert.ok(refs.includes(`src/Main.ts:L1 [function] ${name}`), refs)
      assert.ok(refs.includes(`src/Main.ts:2  export const run = ${name}()`), refs)
      assert.doesNotMatch(`${search}\n${refs}`, /other\.ts/)
      const scoped = await call('batch_search', { ...scope, queries: [{ ...query, path: 'SRC' }] })
      assert.match(scoped, /^src\/Main\.ts$/m)
      const symbols = await call('batch_search', { ...scope, queries: [{ ...query, type: 'symbol', path: 'SRC' }] })
      assert.ok(symbols.includes(`src/Main.ts:1: function ${name}`), symbols)
      for (const output of [outline, search, refs, scoped, symbols]) {
        assert.ok(output.includes(name), output)
        assert.ok(!output.includes(name === 'cachedAlpha' ? 'cachedBravo' : 'cachedAlpha'), output)
      }
      return { outline, search, refs, scoped, symbols }
    }

    const cold = await snapshot('cachedAlpha')
    assert.deepEqual(await snapshot('cachedAlpha'), cold)
    const cache = join(env.AGYRS_PLUGIN_DATA, 'index-cache')
    const saved = () => existsSync(cache) && readdirSync(cache).some(file => !file.startsWith('.') && file.endsWith('.bin'))
    for (let attempt = 0; attempt < 100 && !saved(); attempt++) await delay(20)
    assert.ok(saved(), 'outline followed by full search must persist the index')

    await call('checkpoint', { action: 'mark', label: 'before-edit' })
    await call('apply_edits', { edits: [{ path, target: source('cachedAlpha'), replacement: source('cachedBravo') }] })
    assert.equal(readFileSync(join(cwd, path), 'utf8'), source('cachedBravo') + '\n')
    await snapshot('cachedBravo')
    await call('checkpoint', { action: 'rollback', target: 'before-edit' })
    assert.equal(readFileSync(join(cwd, path), 'utf8'), source('cachedAlpha') + '\n')
    assert.deepEqual(await snapshot('cachedAlpha'), cold)
  })
}
