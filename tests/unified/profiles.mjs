import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { pathToFileURL } from 'node:url'
import { NativeStdioMcpClient, toolText } from '../shell-blackbox/client.mjs'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import {
  root, executable, options, original, FULL_TOOLS_ARG, connect, editRequest, call, shell, text,
} from './support.mjs'

test('host profile aligns advertised and actual code and compact shell budgets', options, async t => {
  for (const [name, limit, eager] of [
    ['codex-mcp-client', 16384, ['batch_search', 'apply_edits', 'read_slices', 'exec']],
    ['Antigravity', 10200, []],
    ['other', 9800, ['batch_search', 'apply_edits', 'quick_outline', 'read_slices', 'exec']],
  ]) {
    const { client, dir } = await connect(t, [], tmpdir(), {
      AGYRS_MAX_INLINE_BYTES: null, AGYRS_SHELL_DEFAULT_PREVIEW_BYTES: null,
      AGYRS_SHELL_STRUCTURED_CONTENT: '0', AGYRS_SHELL_COMPACT_DEFAULT: '1',
    }, name)
    const { tools } = await client.listTools()
    assert.equal(tools.find(tool => tool.name === 'read_slices').inputSchema.properties.max_chars.maximum, limit)
    assert.deepEqual(
      tools.filter(tool => tool._meta?.['anthropic/alwaysLoad']).map(tool => tool.name),
      eager,
    )
    if (name === 'Antigravity') {
      assert.equal(tools.length, 15)
      for (const tool of tools) {
        assert.deepEqual(Object.keys(tool._meta ?? {}).filter(key => key.startsWith('anthropic/')), [], tool.name)
      }
    }
    const lines = 'abcdefghijklmnopqrstuvwxy\n'.repeat(405)
    writeFileSync(join(dir, 'budget.txt'), lines)
    const read = await call(client, 'read_slices', { cwd: dir, slices: [{ path: 'budget.txt' }] })
    assert.equal(read.isError, undefined, text(read))
    if (name === 'codex-mcp-client') {
      assert.match(read.structuredContent.text, /405:abc/)
      assert.equal(read.structuredContent.complete, true)
      assert.match(text(read), /structuredContent\.text/)
    } else {
      assert.equal(read.structuredContent.text, undefined)
      assert.equal(text(read).includes('405:abc'), false, name)
    }
    assert.ok(Buffer.byteLength(JSON.stringify(read)) <= limit)
    const result = await call(client, 'exec', { cwd: dir, command: "printf '%012000d' 0" })
    const payload = JSON.parse(text(result))
    assert.equal(payload.exit_code, 0, name)
    assert.equal(payload.stdout.length === 12000, limit > 12000, name)
    assert.ok(Buffer.byteLength(text(result)) <= limit)
    if (limit < 12000) assert.ok(payload.read_hint && payload.log_id, name)
    const blocked = await call(client, 'exec', { cwd: dir, command: 'git push origin main' })
    const approval = JSON.parse(text(blocked))
    assert.equal(approval.error_code, 'HOST_APPROVAL_REQUIRED')
    const expected = { 'codex-mcp-client': 'exec_command', Antigravity: 'run_command', other: 'host approval flow' }
    assert.ok(approval.hint.includes(expected[name]), approval.hint)
  }
})

test('MCP limits a bare source page only when the file already needs pagination', options, async t => {
  for (const host of ['codex', 'Antigravity']) {
    const { client, dir } = await connect(t, [], tmpdir(), {
      AGYRS_MAX_INLINE_BYTES: null, AGYRS_OUTPUT_PROFILE: host === 'codex' ? 'adaptive' : null,
    }, host)
    const path = 'source.rs'
    const lines = Array.from({ length: 1000 }, (_, i) => '// row ' + (i + 1) + ' ' + 'x'.repeat(40))
    const read = async (slice, args = {}) => {
      const result = await call(client, 'read_slices', { cwd: dir, slices: [slice], ...args })
      assert.equal(result.isError, undefined, toolText(result))
      return { body: toolText(result), ...result.structuredContent }
    }
    writeFileSync(join(dir, path), lines.slice(0, 120).join('\n'))
    const small = await read({ path })
    assert.equal(small.complete, true)
    assert.match(small.body, /120:\/\/ row 120 /)
    writeFileSync(join(dir, path), lines.join('\n'))
    const first = await read({ path })
    assert.equal(first.complete, false)
    assert.ok(Buffer.byteLength(first.body) <= 4096)
    if (host === 'codex') assert.ok(Buffer.byteLength(first.body) <= 2560)
    const shown = first.body.match(/^\d+:\/\/ row /gm).length
    const next = first.cursor.arguments.slices[0]
    assert.equal(next.start_line, shown + 1)
    assert.equal(next.end_line, lines.length)
    assert.match(next.expected_rev, /^[\da-f]{12}$/)
    const replay = await call(client, 'read_slices', first.cursor.arguments)
    assert.equal(replay.isError, undefined, toolText(replay))
    assert.ok(toolText(replay).includes(next.start_line + ':' + lines[shown]))
    assert.ok(Buffer.byteLength(toolText(replay)) > 4096)
    assert.match((await read({ path, start_line: 1, end_line: 120 })).body, /120:\/\/ row 120 /)
    assert.ok(Buffer.byteLength((await read({ path }, { max_chars: 8000 })).body) > 4096)
    const preview = await read({ path }, { preview_lines: 20 })
    assert.equal(preview.cursor.arguments.slices[0].start_line, 21)
  }
})

test('opt-in read budget keeps short slices, extends only for a complete page and respects overrides', options, async t => {
  for (const name of ['codex-mcp-client', 'Antigravity']) {
    const { client, dir } = await connect(t, [], tmpdir(), {
      AGYRS_MAX_INLINE_BYTES: name === 'Antigravity' ? '32768' : null,
      AGYRS_OUTPUT_PROFILE: 'adaptive', AGYRS_LSP_DISABLE: '1',
    }, name)
    const { tools } = await client.listTools()
    const max = tool => tools.find(entry => entry.name === tool).inputSchema.properties.max_chars.maximum
    assert.equal(max('read_slices'), 32768)
    assert.equal(max('batch_search'), name === 'Antigravity' ? 32768 : 16384)
    const slices = []
    for (let i = 0; i < 12; i++) {
      const path = `片段${i}.rs`
      writeFileSync(join(dir, path), Array.from({ length: 20 }, (_, line) =>
        `// sample-${i}-${line}-中文 ${'a'.repeat(37)} "\\"\n`).join(''))
      slices.push({ path, start_line: 1, end_line: 20 })
    }
    const read = async args => {
      const result = await call(client, 'read_slices', { cwd: dir, ...args })
      assert.equal(result.isError, undefined, text(result))
      const body = toolText(result)
      const bytes = Buffer.byteLength(JSON.stringify(result))
      if (name === 'codex-mcp-client') assert.doesNotMatch(text(result), /sample-|padding/)
      else assert.equal(result.structuredContent.text, undefined)
      return { body, bytes, ...result.structuredContent }
    }
    const first = await read({ slices })
    assert.equal(first.complete, true)
    assert.equal(first.body.match(/^\d+:\/\/ sample-/gm).length, 240)
    assert.ok(first.bytes <= 24576)
    const path = 'long.rs'
    writeFileSync(join(dir, path), ('// padding ' + 'x'.repeat(91) + '\n').repeat(480))
    const justOver = await read({ slices: [{ path, start_line: 1, end_line: 255 }] })
    assert.ok(justOver.complete && justOver.bytes > 24576 && justOver.bytes <= 32768)
    const paged = await read({ slices: [{ path, start_line: 1, end_line: 480 }] })
    assert.ok(!paged.complete && paged.cursor && paged.bytes <= 24576)
    const capped = await read({ slices: [{ path }], max_chars: 900 })
    assert.ok(!capped.complete && capped.cursor && Array.from(capped.body).length <= 900)
    if (name === 'codex-mcp-client') {
      const preview = await call(client, 'apply_edits', editRequest(dir, { dry_run: true }))
      assert.equal(preview.structuredContent.write, 'preview')
      assert.match(preview.structuredContent.text, /subject\.txt/)
      assert.doesNotMatch(text(preview), /subject\.txt/)
    }
  }
  for (const [host, cap, expected] of [
    ['Antigravity', '4096', 4096], ['Antigravity', null, 10200], ['codex', '65536', 65536],
  ]) {
    const { client } = await connect(t, [], tmpdir(), {
      AGYRS_MAX_INLINE_BYTES: cap, AGYRS_OUTPUT_PROFILE: 'adaptive',
    }, host)
    const { tools } = await client.listTools()
    for (const name of ['read_slices', 'batch_search']) {
      assert.equal(tools.find(tool => tool.name === name).inputSchema.properties.max_chars.maximum, expected)
    }
  }
})

test('both hosts can replay discovery and recovery examples against real files', options, async t => {
  for (const host of ['codex', 'Antigravity']) {
    const { client, dir } = await connect(t, ['--read-only'], tmpdir(), {}, host)
    mkdirSync(join(dir, 'src'))
    writeFileSync(join(dir, 'src/main.ts'), "import { value } from './lib'\nexport const result = value\n")
    writeFileSync(join(dir, 'src/lib.ts'), "export { value } from './config'\n")
    writeFileSync(join(dir, 'src/config.ts'), 'export const value = 42\n')
    const { tools } = await client.listTools()
    const descriptionOf = name => tools.find(tool => tool.name === name).description
    const searchProps = tools.find(tool => tool.name === 'batch_search').inputSchema.properties
    assert.equal(searchProps.queries.items.properties.context_lines.default, 0)
    assert.equal(searchProps.context_lines, undefined)
    assert.match(descriptionOf('batch_search'), /production-only call chains.*queries\[\]\.exclude_tests:true.*queries\[\]\.enclosing:true/)
    assert.match(searchProps.queries.items.properties.exclude_tests.description, /Omit for renames or all references/)
    assert.match(descriptionOf('batch_search'), /topic glob.*literal text.*old and new names.*\[scope L/)
    assert.match(descriptionOf('batch_search'), /queries\[\]\.enclosing:true.*[Oo]mit definition_body/)
    if (host === 'codex') {
      assert.match(client.instructions, /topic globs and literal text together/)
      assert.match(descriptionOf('batch_search'), /topic globs.*queries\[\]\.path.*production-only call chains/)
    } else {
      assert.doesNotMatch(descriptionOf('batch_search'), /topic globs.*production-only call chains/)
    }
    assert.match(descriptionOf('batch_search'), /broad text\/regex.*repo or directory.*queries\[\]\.context_lines:0.*missing symbols\/ranges/)
    assert.match(descriptionOf('batch_search'), /Batch independent queries.*change terms or scope.*definition_body:true/)
    assert.match(descriptionOf('batch_search'), /queries\[\]\.definition_body:true.*queries\[\]\.enclosing_role:"def"/)
    assert.match(descriptionOf('batch_search'), /queries\[\]\.definition_body:true.*\[def\].*\[ref in /)
    assert.match(descriptionOf('read_slices'), /Batch symbols\/ranges.*Fill gaps only/)
    assert.match(descriptionOf('read_slices'), /[Oo]ne call across files/)
    if (host === 'codex') assert.match(client.instructions, /one read_slices.*symbols per file.*slice per range/)
    assert.match(descriptionOf('quick_outline'), /Skip if source suffices.*one turn/)
    for (const [name, expected] of [
      ['batch_search', /src\/config\.ts/],
      ['quick_outline', /src\/main\.ts/],
      ['analyze', /src\/config\.ts \[dep hop:2,/],
    ]) {
      const description = tools.find(tool => tool.name === name).description
      const examples = [...description.matchAll(/\{.*?\}(?=\.)/g)].map(match => JSON.parse(match[0]))
      const example = examples[0]
      if (name !== 'analyze') {
        if (host === 'Antigravity') assert.match(description, /no separate entry read.*call_mcp_tool.*ToolName=analyze/)
        else assert.doesNotMatch(description, /call_mcp_tool|ToolName=|Antigravity/)
        assert.deepEqual(examples[1], { action: 'pack_context', paths: ['src/main.ts'], from_deps: 2 })
      } else {
        const search = tools.find(tool => tool.name === 'batch_search')
        assert.ok(search.description.includes(JSON.stringify(example)))
        assert.match(search.description, /All calls: check aliases/)
        if (host === 'codex') assert.match(search.description, /analyze\(action=symbol_refs,symbol,def_file\)/)
        else assert.doesNotMatch(search.description, /symbol_refs/)
      }
      const result = await call(client, name, { ...example, cwd: dir })
      assert.equal(result.isError, undefined, toolText(result))
      assert.match(toolText(result), expected)
      const invalid = name === 'analyze'
        ? [{}, { action: 'pack_context' }, { action: 'pack_context', paths: [''] },
          { action: 'pack_context', path: 'src/main.ts' }]
        : [{}]
      for (const args of invalid) {
        const error = await call(client, name, { ...args, cwd: dir })
        assert.equal(error.isError, true, toolText(error))
        assert.ok(toolText(error).includes(JSON.stringify(example)), toolText(error))
      }
    }
    const refs = await call(client, 'analyze', {
      cwd: dir, action: 'semantic_refs', file: 'src/config.ts', line: 1, column: 13,
    })
    assert.equal(refs.isError, true)
    assert.match(toolText(refs), /'path'.*1-based 'line'.*0-based UTF-16 'character'/)
  }
})

test('search and outline omit unavailable analyze routes on both hosts', options, async t => {
  for (const host of ['codex', 'Antigravity']) {
    const { client } = await connect(t, ['--tools', 'batch_search,quick_outline'], tmpdir(), {}, host)
    const { tools } = await client.listTools()
    assert.doesNotMatch(client.instructions ?? '', /analyze|symbol_refs|task_context|pack_context/)
    assert.doesNotMatch(client.instructions ?? '', /read_slices/)
    assert.deepEqual(tools.map(tool => tool.name).sort(), ['batch_search', 'quick_outline'])
    assert.match(tools.find(tool => tool.name === 'batch_search').description, /check aliases/)
    for (const tool of tools) {
      assert.doesNotMatch(tool.description, /analyze|symbol_refs|task_context|pack_context|call_mcp_tool/)
    }
  }
})

test('Codex pinned references show distant aliases and separate namesakes in one call', options, async t => {
  const { client, dir } = await connect(t, ['--read-only'], tmpdir(), {}, 'codex')
  assert.match(client.instructions, /analyze\(action=symbol_refs,symbol,def_file\).*exclude_tests=true/)
  writeFileSync(join(dir, 'maths.py'), 'def compute(x): return x\n')
  writeFileSync(join(dir, 'remote.py'), 'from maths import compute as calc\n' + '\n'.repeat(40) + 'print(calc(1))\n')
  writeFileSync(join(dir, 'module.py'), 'import maths as m\nprint(m.compute(2))\n')
  writeFileSync(join(dir, 'legacy.py'), 'def compute(x): return 0\nprint(compute(5))\n')
  writeFileSync(join(dir, 'test_maths.py'), 'from maths import compute\nprint(compute(7))\n')
  const result = await call(client, 'analyze', {
    cwd: dir, action: 'symbol_refs', symbol: 'compute', def_file: 'maths.py', exclude_tests: true,
  })
  const body = toolText(result)
  assert.equal(result.isError, undefined, body)
  const importers = body.split('## Confirmed Importers')[1]?.split('\n## ')[0] ?? ''
  assert.match(importers, /remote\.py:42 .*calc\(1\)/)
  assert.match(importers, /module\.py:2 .*m\.compute\(2\)/)
  assert.doesNotMatch(importers, /legacy\.py/)
  assert.doesNotMatch(body, /test_maths\.py/)
  assert.match(body, /## Import hints\n- module\.py:1  maths as m/)
  assert.equal(body.match(/remote\.py:1\b/g)?.length, 1)
})

test('paired repair runs share scoped tools and deliver the first deduplicated reply', options, async t => {
  const launch = spawnSync(process.execPath, ['tests/phase1-workflows.mjs', '--host-args'], {
    cwd: root, encoding: 'utf8', windowsHide: true,
  })
  assert.equal(launch.status, 0, launch.stderr)
  const { codex, agy } = JSON.parse(launch.stdout)
  const server = 'plugins.agyrs@agyrs-local.mcp_servers.agyrs'
  const actions = ['checkpoint', 'apply_edits', 'exec']
  const tools = JSON.parse(codex[3].split('=')[1])
  assert.deepEqual(codex, [
    '--sandbox', 'workspace-write', '-c', server + '.enabled_tools=' + JSON.stringify(tools),
    ...actions.flatMap(name => ['-c', server + '.tools.' + name + '.approval_mode="approve"']),
  ])
  const denied = ['rename_symbol', 'code_actions', 'exec_batch']
  const rule = name => 'mcp(agyrs_agyrs/' + name + ')'
  const permissions = { allow: tools.map(rule), deny: denied.map(rule) }
  assert.deepEqual(agy, ['--mode', 'accept-edits', '--settings', JSON.stringify({ permissions })])
  for (const host of ['codex', 'Antigravity']) {
    const { client, dir } = await connect(t, host === 'codex' ? FULL_TOOLS_ARG : [], tmpdir(), {
      AGYRS_OUTPUT_PROFILE: host === 'codex' ? 'adaptive' : null, AGYRS_SHELL_STRUCTURED_CONTENT: '0',
    }, host)
    const listed = (await client.listTools()).tools
    if (host === 'Antigravity') {
      assert.deepEqual(listed.map(tool => tool.name).sort(), [...tools, ...denied].sort())
      const description = name => listed.find(tool => tool.name === name).description
      assert.match(description('batch_search'), /analyze.*task_context.*query.*first/)
      assert.match(description('read_slices'), /cursor\.arguments.*resume request/)
    } else {
      assert.ok(client.instructions.includes('text(r.structuredContent?.text ?? r.content)'))
    }
    const enabled = listed.filter(tool => tools.includes(tool.name))
    assert.deepEqual(enabled.map(tool => tool.name).sort(), [...tools].sort())
    assert.deepEqual(enabled.filter(tool => !tool.annotations.readOnlyHint).map(tool => tool.name).sort(), [...actions].sort())
    const path = 'lib.rs'
    const lines = Array.from({ length: 380 }, (_, i) => '// line ' + (i + 1))
    lines[0] = 'fn read_header() {}'
    writeFileSync(join(dir, path), lines.join('\n'))
    const run = async (name, args) => {
      const result = await call(client, name, { cwd: dir, ...args })
      const body = toolText(result)
      assert.equal(result.isError, undefined, body)
      return body
    }
    assert.match(await run('analyze', { action: 'task_context', query: 'read_header' }), /lib\.rs:1/)
    const request = { dedup: true, slices: [{ path, start_line: 1, end_line: 380 }] }
    const first = await run('read_slices', request)
    assert.deepEqual(first.match(/^\d+:.*$/gm), lines.map((line, i) => (i + 1) + ':' + line))
    assert.match(await run('read_slices', request), /Unchanged/)
    assert.match(await run('checkpoint', { action: 'list' }), /Checkpoints/)
    assert.match(await run('apply_edits', editRequest(dir, { dry_run: true })), /0 files modified/)
    const check = await shell(client, 'exec', { cwd: dir, command: 'echo agyrs-ok' })
    assert.equal(check.exit_code, 0)
    assert.equal(check.stdout.trim(), 'agyrs-ok')
  }
})

test('Codex adaptive errors keep the message and edit receipt within the response budget', options, async t => {
  for (const limit of [1024, 16384]) {
    const { client, dir } = await connect(t, ['--profile', 'code'], tmpdir(), {
      AGYRS_OUTPUT_PROFILE: 'adaptive', AGYRS_MAX_INLINE_BYTES: String(limit),
    }, 'codex')
    const error = await call(client, 'apply_edits', editRequest(dir, { verify: 'echo unavailable' }))
    assert.equal(error.isError, true)
    assert.match(text(error), /Command execution is disabled/)
    assert.equal(error.structuredContent.write, 'none')
    assert.equal(error.structuredContent.verify_status, 'skipped')
    assert.ok(Buffer.byteLength(JSON.stringify(error)) <= limit)
    assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), original)
  }
})

test('invalid output profiles stop schema and MCP startup with a usage error', options, () => {
  for (const command of ['schema', 'mcp']) {
    const result = spawnSync(executable, [command], {
      cwd: root, encoding: 'utf8', env: { ...process.env, AGYRS_OUTPUT_PROFILE: 'adpative' },
      input: '', windowsHide: true, timeout: 10000,
    })
    assert.equal(result.status, 2, result.stderr)
    assert.match(result.stderr, /AGYRS_OUTPUT_PROFILE.*adaptive/)
  }
})

test('Codex receives code text alongside cursors, trace evidence and edit receipts', options, async t => {
  const { client, dir } = await connect(t, ['--profile', 'code'], tmpdir(), {
    AGYRS_HOST_PROFILE: 'codex', AGYRS_LSP_DISABLE: '1',
  })
  const path = 'entry.rs'
  writeFileSync(join(dir, path), 'fn start() { mid(); mid(); }\nfn mid() { end(); }\nfn end() {}\n')
  const read = async (name, args) => {
    const result = await call(client, name, { cwd: dir, ...args })
    assert.equal(result.isError, undefined, text(result))
    assert.equal(result.structuredContent.text, text(result), name)
    return result.structuredContent
  }
  const slices = [{ path }]
  const initial = await read('read_slices', { slices })
  assert.match(initial.text, /fn start\(\)/)
  const since_rev = initial.text.match(/\[rev:([a-f0-9]{12})/)?.[1]
  assert.ok(since_rev)
  assert.match((await read('read_slices', { slices, since_rev })).text, /Unchanged/)
  const first = await read('batch_search', { queries: [{ type: 'ast', language: 'rs', pattern: 'mid()', path, max_results: 1 }] })
  assert.match(first.text, /entry\.rs/)
  assert.equal(first.complete, false)
  const last = await read(first.cursor.tool, first.cursor.arguments)
  assert.equal(last.complete, true)
  assert.notEqual(last.text, first.text)
  const trace = await read('trace', { symbol: 'start', to: 'end' })
  assert.match(trace.text, /-> mid[\s\S]*-> end/)
  assert.equal(typeof trace.complete, 'boolean')
  const denied = await call(client, 'apply_edits', editRequest(dir, { format: true }))
  assert.equal(denied.isError, true)
  assert.equal(denied.structuredContent.write, 'none')
  assert.equal(denied.structuredContent.text, text(denied))
  assert.match(denied.structuredContent.text, /format/i)
})

test('Codex dense pages preserve every line across the wire limit', options, async t => {
  const limit = 4096
  const { client, dir } = await connect(t, [], tmpdir(), { AGYRS_MAX_INLINE_BYTES: String(limit) }, 'codex')
  const path = 'dense.txt'
  const lines = Array.from({ length: 170 }, (_, index) => `line-${index} 猫🐾 "\\quoted\\"`)
  writeFileSync(join(dir, path), lines.join('\n') + '\n')
  const seen = []
  let args = { slices: [{ path }] }
  for (let page = 0; page < 10; page++) {
    const result = await call(client, 'read_slices', { cwd: dir, ...args })
    assert.equal(result.isError, undefined, text(result))
    assert.ok(Buffer.byteLength(JSON.stringify({ jsonrpc: '2.0', id: page, result })) <= limit)
    const { text: body, cursor, complete } = result.structuredContent
    for (const match of body.matchAll(/^\d+:(.+)$/gmu)) seen.push(match[1])
    if (complete) break
    assert.equal(cursor.tool, 'read_slices')
    assert.match(cursor.arguments.slices[0].expected_rev, /^[a-f0-9]{12}$/)
    args = cursor.arguments
  }
  assert.deepEqual(seen, lines)
})

test('Codex replays spilled search pages and next_results without losing or repeating hits', options, async t => {
  const limit = 4096
  const { client, dir } = await connect(t, [], tmpdir(), { AGYRS_MAX_INLINE_BYTES: String(limit) }, 'codex')
  const path = 'dense.rs'
  const lines = Array.from({ length: 96 }, (_, i) =>
    `pub fn search_item_${i}() -> &'static str { "中文 🐾 C:\\\\src\\\\quoted\\\\example.rs" }`,
  )
  writeFileSync(join(dir, path), lines.join('\n') + '\n')
  const seen = []
  async function read({ tool, arguments: args }) {
    const id = client.nextId
    const result = await call(client, tool, { cwd: dir, ...args })
    assert.equal(result.isError, undefined, text(result))
    assert.ok(Buffer.byteLength(JSON.stringify({ jsonrpc: '2.0', id, result })) <= limit)
    const page = result.structuredContent
    // A spill read prefixes each search row with its line number in the spill file.
    for (const [, number, code] of page.text.matchAll(/^(?:\d+:)?[ \t]*(\d+): (.+)$/gmu)) {
      assert.equal(Number(number), seen.length + 1)
      seen.push(code)
    }
    return page
  }

  let search = {
    tool: 'batch_search',
    arguments: { max_chars: 700, queries: [{ type: 'text', path, pattern: 'search_item_', max_results: 40 }] },
  }
  for (const end of [40, 80, 96]) {
    assert.equal(search.tool, 'batch_search')
    let page = await read(search)
    search = page.next_results?.cursor
    assert.equal(page.complete, false)
    while (!page.complete) {
      assert.equal(page.cursor.tool, 'read_slices')
      const previous = seen.length
      page = await read(page.cursor)
      assert.ok(seen.length > previous, 'spill cursor must advance')
    }
    assert.equal(seen.length, end)
  }
  assert.equal(search, undefined)
  assert.deepEqual(seen, lines)
})

test('explicit host, budget, eager and code permissions take precedence over client identity', options, async t => {
  const { client, dir } = await connect(t, ['--profile', 'code', '--eager-tools', 'analyze'], tmpdir(), {
    AGYRS_HOST_PROFILE: 'generic', AGYRS_MAX_INLINE_BYTES: '4096',
  }, 'codex')
  const { tools } = await client.listTools()
  assert.equal(tools.find(tool => tool.name === 'read_slices').inputSchema.properties.max_chars.maximum, 4096)
  assert.deepEqual(tools.filter(tool => tool._meta?.['anthropic/alwaysLoad']).map(tool => tool.name), ['analyze'])
  assert.equal(tools.some(tool => tool.name === 'exec'), false)
  const result = await call(client, 'apply_edits', editRequest(dir, { format: true }))
  assert.equal(result.isError, true)
  assert.equal(result.structuredContent.write, 'none')
  assert.equal(result.structuredContent.text, undefined)
  for (const name of ['apply_edits', 'rename_symbol']) {
    const denied = await call(client, name, { cwd: 'C:relative', verify: 'echo not-run' })
    assert.equal(denied.isError, true)
    assert.equal(denied.structuredContent.write, 'none')
    assert.equal(denied.structuredContent.verify, 'skipped')
  }
  assert.equal(readFileSync(join(dir, 'subject.txt'), 'utf8'), original)
})

test('both hosts return short definitions and fill the remaining gaps in one mixed read', options, async t => {
  for (const host of ['codex', 'Antigravity']) {
    const { client, dir } = await connect(t, ['--read-only'], tmpdir(), {}, host)
    writeFileSync(join(dir, 'values.rs'), [
      'fn scale(x: u8) -> u8 {', '    x * 3', '}',
      'fn offset() -> u8 {', '    7', '}',
      'fn lower() -> u8 { 1 }', 'fn upper() -> u8 { 99 }',
    ].join('\n'))
    writeFileSync(join(dir, 'entry.rs'), [
      'const MIN: u8 = 2;', 'fn caller() -> u8 {', '    scale(offset())', '}', 'const MAX: u8 = 40;',
    ].join('\n'))
    mkdirSync(join(dir, 'tests'))
    writeFileSync(join(dir, 'tests/check.rs'), 'fn sample() -> u8 {\n    scale(1)\n}\n')
    const search = await call(client, 'batch_search', { cwd: dir, queries: [
      { type: 'text', pattern: 'scale', definition_body: true },
      { type: 'regex', pattern: 'offset', enclosing_role: 'def' },
    ] })
    assert.equal(search.isError, undefined, toolText(search))
    const [scale, offset] = toolText(search).split(/^## Query /m).slice(1)
    const rev = scale.match(/\[def fn scale [^\]]+\] \[rev:([a-f0-9]{12})\]\nfn scale[^\n]*\n    x \* 3\n}/)?.[1]
    assert.ok(rev, scale)
    assert.match(scale, /\[ref in fn caller /)
    assert.match(scale, /\[ref in fn sample /)
    const production = await call(client, 'batch_search', { cwd: dir, queries: [
      { type: 'text', pattern: 'scale', exclude_tests: true, enclosing: true },
    ] })
    assert.equal(production.isError, undefined, toolText(production))
    assert.match(toolText(production), /\[ref in fn caller /)
    assert.doesNotMatch(toolText(production), /sample|check\.rs/)
    assert.match(offset, /\[def fn offset [^\]]+\].*\nfn offset[^\n]*\n    7\n}/)
    assert.doesNotMatch(offset, /\[ref in /)
    const gaps = await call(client, 'read_slices', { cwd: dir, slices: [
      { path: 'values.rs', symbols: ['lower', 'upper'], expected_rev: rev },
      { path: 'entry.rs', start_line: 1, end_line: 1 },
      { path: 'entry.rs', start_line: 5, end_line: 5 },
    ] })
    const body = toolText(gaps)
    assert.equal(gaps.isError, undefined, body)
    assert.match(body, /fn lower\(\) -> u8 \{ 1 }/)
    assert.match(body, /fn upper\(\) -> u8 \{ 99 }/)
    assert.match(body, /const MIN: u8 = 2;/)
    assert.match(body, /const MAX: u8 = 40;/)
    assert.doesNotMatch(body, /fn scale|fn offset|fn caller/)
  }
})

test('both hosts identify same-named Rust methods without dropping references', options, async t => {
  for (const host of ['codex', 'Antigravity']) {
    const { client, dir } = await connect(t, ['--read-only'], tmpdir(), {}, host)
    writeFileSync(join(dir, 'queue.rs'), [
      'impl Queue {', '    fn push(&self) {}', '}',
      'impl Stack {', '    fn push(&self) {}', '}',
      'fn forward(dst: &Queue) {', '    dst.push();', '}',
    ].join('\n'))
    const result = await call(client, 'batch_search', { cwd: dir, queries: [
      { type: 'regex', pattern: 'push(_one)?', enclosing: true },
      { type: 'text', pattern: 'fn forward', enclosing: true },
    ] })
    const body = toolText(result)
    assert.equal(result.isError, undefined, body)
    assert.match(body, /\(2 def, 1 ref\)/)
    const scopedRev = body.match(/queue\.rs \[rev:([a-f0-9]{12})\]/)?.[1]
    assert.ok(scopedRev, body)
    assert.ok(body.includes(`[rev:${scopedRev}]\nfn forward`), body)
    assert.match(body, /\[scope L1\] impl Queue \{/)
    assert.match(body, /\[scope L4\] impl Stack \{/)
    assert.match(body, /\[ref in fn forward [^\]]+\] +dst\.push\(\);\n +\[scope L7\] fn forward\(dst: &Queue\) \{/)
    assert.match(body, /\[rev:[a-f0-9]{12}\]\nfn forward\(dst: &Queue\) \{\n    dst\.push\(\);\n}/)
  }
})

test('both hosts show a shared Rust parameter list once and keep call sites intact', options, async t => {
  for (const host of ['codex', 'Antigravity']) {
    const { client, dir } = await connect(t, ['--read-only'], tmpdir(), {}, host)
    const path = 'worker.rs'
    writeFileSync(join(dir, path), [
      'impl Worker {',
      '    fn start(&self) {', '        self.set(true);', '    }',
      '    fn stop(&self) {', '        self.set(false);', '    }',
      '    fn set(&self, active: bool) {', '        send(active);', '    }', '}',
    ].join('\r\n'))
    const queries = ['start', 'stop'].map(pattern => ({
      type: 'text', pattern, path, definition_body: true, exclude_tests: true,
    }))
    const result = await call(client, 'batch_search', { cwd: dir, queries })
    const body = toolText(result)
    assert.equal(result.isError, undefined, body)
    assert.equal(body.match(/worker\.rs/g)?.length, 2)
    assert.equal(body.match(/\[same impl L8\] fn set\(&self, active: bool\)/g)?.length, 1, body)
    assert.match(body, /self\.set\(true\);/)
    assert.match(body, /self\.set\(false\);/)
    assert.doesNotMatch(body, /send\(active\)/)
    const wrong = await call(client, 'batch_search', { cwd: dir, queries, exclude_tests: true })
    assert.equal(wrong.isError, true)
    assert.match(toolText(wrong), /queries\[\]\.exclude_tests/)
  }
})

test('contextual hits supply file revisions for strict edits on both hosts', options, async t => {
  for (const host of ['codex', 'Antigravity']) {
    const { client, dir } = await connect(t, [], tmpdir(), {}, host)
    const path = 'feature.rs'
    const source = '\uFEFF// 示例\r\nfn before() {}\r\n'
    writeFileSync(join(dir, path), source)
    const broad = await call(client, 'batch_search', { cwd: dir, queries: [
      { type: 'text', pattern: 'before', context_lines: 0 },
    ] })
    assert.match(text(broad), /feature\.rs[\s\S]*fn before/)
    assert.doesNotMatch(text(broad), /示例/)
    const implicit = await call(client, 'batch_search', { cwd: dir, queries: [
      { type: 'text', pattern: 'before' },
    ] })
    assert.equal(text(implicit), text(broad))
    const gap = await call(client, 'read_slices', { cwd: dir, slices: [
      { path, start_line: 1, end_line: 1 },
    ] })
    assert.match(text(gap), /示例/)
    assert.doesNotMatch(text(gap), /fn before/)
    const search = await call(client, 'batch_search', { cwd: dir, queries: [
      { type: 'glob', pattern: '**/*feature*' },
      { type: 'text', pattern: 'before', enclosing: true, context_lines: 1 },
    ] })
    const rev = text(search).match(/feature\.rs \[rev:([a-f0-9]{12})\]/)?.[1]
    assert.ok(rev, text(search))
    const edit = target => call(client, 'apply_edits', {
      cwd: dir, strict_rev: true, edits: [{ path, expected_rev: rev, target, replacement: 'after' }],
    })
    const applied = await edit('before')
    assert.equal(applied.isError, undefined, text(applied))
    const stale = await edit('示例')
    assert.equal(stale.isError, true, text(stale))
    assert.match(text(stale), /rev/i)
    assert.equal(readFileSync(join(dir, path), 'utf8'), source.replace('before', 'after'))
  }
})

test('search and analysis distinguish lexical, static and partial results', options, async t => {
  const { client, dir } = await connect(t, [], tmpdir(), { AGYRS_LSP_DISABLE: '1' })
  writeFileSync(join(dir, 'input.rs'), 'pub fn original() {}\noriginal();\n')
  const search = await call(client, 'batch_search', { cwd: dir, queries: [
    { type: 'text', pattern: 'original', path: 'subject.txt', enclosing: true },
    { type: 'text', pattern: 'original', path: 'input.rs', enclosing_role: 'def', definition_body: true },
    { type: 'text', pattern: 'original', path: 'input.rs', max_results: 1 },
  ] })
  const sections = text(search).split(/^## Query /m).slice(1)
  assert.match(sections[0], /\[lexical\]/)
  assert.doesNotMatch(sections[0], /\[static\]/)
  assert.match(sections[1], /\[static\]/)
  assert.match(sections[2], /\[partial\]/)
  const refs = await call(client, 'analyze', { cwd: dir, action: 'semantic_refs', symbol: 'original', paths: ['.'] })
  assert.match(text(refs), /^\[static\] \[fallback:/)
  assert.doesNotMatch(text(refs), /\[semantic\]/)
})

test('stateless MCP 2026 negotiates host from the first tools/list and keeps it stable', options, t => {
  const frames = ['codex', 'other'].map((name, index) => JSON.stringify({
    jsonrpc: '2.0', id: index + 1, method: 'tools/list', params: { _meta: {
      'io.modelcontextprotocol/protocolVersion': '2026-07-28',
      'io.modelcontextprotocol/clientInfo': { name, version: '1' },
    } },
  }))
  const state = mkdtempSync(join(tmpdir(), 'agyrs-stateless-'))
  t.after(() => rmSync(state, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 }))
  for (const [profile, limit] of [[null, 16384], ['adaptive', 32768]]) {
    const env = buildIsolatedEnv(state, {
      AGYRS_SESSION_IPC: '0', AGYRS_OUTPUT_PROFILE: profile,
    })
    const child = spawnSync(executable, ['mcp', '--tools', 'read_slices'], {
      cwd: root, windowsHide: true, env, input: frames.join('\n') + '\n', encoding: 'utf8', timeout: 15000,
    })
    assert.equal(child.status, 0, child.stderr)
    const replies = child.stdout.trim().split(/\r?\n/).map(line => JSON.parse(line))
    assert.equal(replies.length, 2)
    for (const { result } of replies) assert.equal(result.tools[0].inputSchema.properties.max_chars.maximum, limit)
  }
})

test('escaped MCP results preserve complete spill paths and continuation notes', options, async t => {
  const { client, dir } = await connect(t)
  const source = Array.from({ length: 400 }, (_, index) =>
    `pub fn spill_item_${index}(input: &str, count: usize) -> &'static str { "C:\\\\src\\\\quoted\\\\file.rs" }\n`,
  ).join('')
  writeFileSync(join(dir, 'dense.rs'), source)
  for (const [name, args, note] of [
    ['read_slices', { slices: [{ path: 'dense.rs' }] }, /\[resume (?:slice|request):/],
    ['read_slices', { slices: [{ path: 'dense.rs' }], max_chars: 1500 }, /\[resume (?:slice|request):/],
    ['batch_search', { queries: [{ type: 'text', pattern: 'spill_item_', max_results: 200 }] }, /\[truncated:/],
    ['quick_outline', { paths: ['dense.rs'], signatures: true, max_chars: 9800 }, /omitted|more|truncated/],
  ]) {
    const result = await call(client, name, args)
    const body = text(result)
    assert.equal(Boolean(result.isError), false, body)
    assert.ok(Buffer.byteLength(JSON.stringify({ jsonrpc: '2.0', id: 1, result })) <= 9800, name)
    assert.ok([...body].length <= (args.max_chars ?? 9800), name)
    assert.match(body, note)
    const path = body.match(/\[full output spilled \([^)]+\): (.+) — read_slices by line range\]$/u)?.[1]
    assert.ok(path && existsSync(path), `${name}: ${body.slice(-350)}`)
    if (name === 'read_slices') {
      const last = Number(body.match(/truncated at L(\d+)\//)?.[1])
      assert.ok(last > 0 && body.includes(`fn spill_item_${last - 1}(`), body.slice(-450))
    }
  }
  const tiny = await call(client, 'read_slices', { slices: [{ path: 'dense.rs' }], max_chars: 64 })
  assert.ok([...text(tiny)].length <= 64 && (text(tiny).includes('max_chars') || existsSync(text(tiny))), text(tiny))
  const cursor = tiny.structuredContent.cursor
  assert.equal(cursor.tool, 'read_slices')
  const prefix = text(tiny).match(/^1:([^\n]+)/u)[1]
  const next = cursor.arguments.slices[0]
  assert.equal(next.start_line, 1)
  assert.equal(next.start_char, [...prefix].length)
  assert.match(next.expected_rev, /^[0-9a-f]{12}$/)
  const resumed = await call(client, cursor.tool, cursor.arguments)
  const suffix = text(resumed).match(/^1:([^\n]+)/mu)[1]
  assert.equal(prefix + suffix, source.split('\n')[0])
})

test('shell first call publishes hook policies for all client roots', options, async t => {
  const state = mkdtempSync(join(tmpdir(), 'agyrs-root-policy-'))
  const roots = ['first', 'second'].map(name => join(state, name))
  for (const dir of roots) mkdirSync(join(dir, 'protected'), { recursive: true })
  const client = new NativeStdioMcpClient({ name: 'roots-policy', version: '1' }, { capabilities: { roots: { listChanged: true } } })
  t.after(async () => {
    try { await client.close() } finally {
      rmSync(state, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
    }
  })
  client.setRequestHandler('roots/list', async () => ({ roots: roots.map(dir => ({ uri: pathToFileURL(dir).href })) }))
  const args = ['mcp', ...roots.flatMap(dir => ['--read-only-dir', join(dir, 'protected')])]
  await client.connect({ command: executable, args, cwd: state, env: buildIsolatedEnv(state) })
  const result = await call(client, 'exec', { command: 'echo ready' })
  assert.equal(Boolean(result.isError), false, text(result))
  const policyDir = join(state, 'plugin-data', 'hook-state')
  const policies = readdirSync(policyDir).filter(name => /^policy-.*\.json$/.test(name))
  assert.equal(policies.length, 2)
  const paths = policies.flatMap(name => JSON.parse(readFileSync(join(policyDir, name), 'utf8')).owners.flatMap(owner => owner.dirs))
  const norm = p => realpathSync.native(p).toLowerCase()
  const normPaths = paths.map(norm)
  for (const dir of roots) assert.ok(normPaths.includes(norm(join(dir, 'protected'))), JSON.stringify(paths))
})

test('prefix budget counts rendered headers and instructions but excludes on-demand bodies', options, () => {
  const result = spawnSync(process.execPath, ['scripts/prefix-budget.mjs', '--bin', executable, '--json'], {
    cwd: root, encoding: 'utf8', timeout: 30_000,
  })
  assert.equal(result.status, 0, result.stderr)
  const { report } = JSON.parse(result.stdout)
  assert.deepEqual(report.turn0Summary, report.profiles.antigravity.turn0Summary)
  for (const [name, count, rule] of [
    ['antigravity', 15, 'plugin/rules/AGENTS.windows.md'],
    ['antigravity-code', 11, 'plugin/rules/AGENTS.windows-code.md'],
    ['codex', 19, null],
  ]) {
    const { mcp, skills, sessionStart, turn0Summary } = report.profiles[name]
    assert.equal(mcp.toolCount, count)
    assert.equal(sessionStart.hook, name === 'codex' ? 'hook-codex SessionStart' : 'session-start')
    assert.ok(mcp.allBytes > mcp.eagerBytes && mcp.eagerBytes > 0)
    assert.equal(mcp.hostMeasuredBytes, null)
    assert.equal(turn0Summary.budgetedSchemaBytes, mcp.eagerBytes)
    const expected = ['apply_edits', 'batch_search', 'read_slices']
    if (name !== 'codex') expected.push('quick_outline')
    if (name !== 'antigravity-code') expected.push('exec')
    assert.deepEqual(mcp.eagerTools.sort(), expected.sort())
    assert.ok(mcp.deterministic && sessionStart.deterministic && mcp.instructionsBytes > 0)
    const headers = Object.values(skills.files).reduce((sum, file) => sum + file.frontmatterBytes, 0)
    assert.ok(headers > 0 && skills.bodyBytes > headers)
    assert.equal(turn0Summary.skillFrontmatterBytes, headers)
    assert.equal(turn0Summary.totalBytes, (rule ? report.rules[rule].bytes : 0) + headers +
      mcp.instructionsBytes + mcp.eagerBytes + sessionStart.stableBytes)
  }
  for (const [name, count, eager] of [
    ['antigravity-read-only', 9, ['batch_search', 'quick_outline', 'read_slices']],
    ['antigravity-filtered', 3, ['apply_edits', 'batch_search']],
  ]) {
    const { mcp, turn0Summary } = report.profiles[name]
    assert.equal(mcp.toolCount, count)
    assert.deepEqual(mcp.eagerTools.sort(), eager)
    assert.ok(turn0Summary.ruleBytes > 0 && turn0Summary.ruleBytes < report.turn0Summary.ruleBytes)
    assert.ok(turn0Summary.totalBytes <= report.turn0Summary.limitBytes)
  }
})

test('profile skills agree across CLI export, prompts and resource fingerprints', options, async t => {
  for (const args of [
    ['--profile', 'code'], ['--profile', 'code+verify'], ['--profile', 'shell'],
    ['--tools', 'apply_edits,log_read,batch_search'], ['--tools', 'rename_symbol,exec'],
  ]) {
    const { client, dir, state } = await connect(t, args)
    assert.match(client.instructions, /absolute cwd when the tool accepts it/)
    const exported = spawnSync(executable, ['schema', '--skills', ...args], {
      cwd: dir, env: buildIsolatedEnv(state, { AGYRS_HOST_PROFILE: null }), encoding: 'utf8',
    })
    assert.equal(exported.status, 0, exported.stderr)
    const { skills } = JSON.parse(exported.stdout)
    const { prompts } = await client.listPrompts()
    const { resources } = await client.request('resources/list', {})
    for (const [skill, { text: markdown }] of Object.entries(skills)) {
      const uri = `skill://${skill}/SKILL.md`
      const name = `${skill}-guide`
      const entry = prompts.find(prompt => prompt.name === name)
      const meta = resources.find(resource => resource.uri === uri)
      assert.equal(Boolean(entry), markdown !== null)
      assert.equal(Boolean(meta), markdown !== null)
      if (!markdown) continue
      assert.doesNotMatch(markdown, /<!-- agyrs:/)
      if (skill === 'agyrs-code-intel' && args[1] === 'code') {
        assert.match(markdown, /All calls: .*aliases.*symbol_refs.*def_file/)
      }
      assert.equal(client.instructions.split(name).length - 1, 1, name)
      const prompt = await client.getPrompt({ name })
      assert.equal((await client.request('resources/read', { uri })).contents[0].text, markdown)
      assert.equal(prompt.messages[0].content.text, markdown.replace(/^---\r?\n[\s\S]*?\r?\n---\r?\n/, '').trim())
      assert.equal(meta.size, Buffer.byteLength(markdown))
      assert.equal(meta._meta.sha256, createHash('sha256').update(markdown).digest('hex'))
      assert.equal(meta.description, entry.description)
      assert.equal(prompt.description, entry.description)
      const all = `${entry.description}\n${markdown}`
      if (args[1] === 'code') {
        if (skill === 'agyrs-code-intel') assert.match(all, /## Read-only CLI fallbacks/)
        assert.doesNotMatch(all, /\bexec\b|exec_batch|job_|log_read|verify|format: true|and `tests`|tests: "zero"/i)
      }
      if (args[1] === 'code+verify') {
        assert.match(all, /verify_delta/)
        assert.doesNotMatch(all, /\bexec\b|exec_batch|job_|log_read|verify_cwd|format: true/)
      }
      if (args[1] === 'shell') assert.doesNotMatch(all, /apply_edits|rename_symbol|verify_delta/)
    }
  }
})

test('host profile scopes skill guides across CLI export, prompts and resources', options, async t => {
  for (const [clientName, hostEnv, args, required, forbidden] of [
    ['Antigravity', 'antigravity', ['--profile', 'code'], [/## Read-only CLI fallbacks/, /`edit_file` \/ `write_file`/], [/Codex/, /agyrs-codex/, /apply_patch/, /exec_command/, /tests: "zero"/]],
    ['Antigravity', 'antigravity', [], [/`run_command`/, /AGYRS_SHELL_SCRUB_ENV=0/, /tests: "zero"/], [/Codex/, /apply_patch/, /exec_command/]],
    ['codex-mcp-client', 'codex', FULL_TOOLS_ARG, [/In Codex, discover deferred tools/, /`exec_command`/, /`apply_patch`/, /AGYRS_SHELL_SCRUB_ENV=1/, /`job_wait`/,
      /`agyrs inspect`/, /`agyrs exec_batch`/, /`agyrs job_wait`/, /`720:`/, /structuredContent\.text/], [/Antigravity/, /`run_command`/, /`manage_task`/, /`read_file`/]],
  ]) {
    const { client, dir, state } = await connect(t, args, tmpdir(), {}, clientName)
    const exported = spawnSync(executable, ['schema', '--skills', ...args], {
      cwd: dir, env: buildIsolatedEnv(state, { AGYRS_HOST_PROFILE: hostEnv }), encoding: 'utf8',
    })
    assert.equal(exported.status, 0, exported.stderr)
    const { skills } = JSON.parse(exported.stdout)
    const codeGuide = skills['agyrs-code-intel'].text
    assert.match(codeGuide, /pack_context.*Reuse .*full.*gaps/)
    assert.match(codeGuide, /queries\[\]\.definition_body:true/)
    assert.match(codeGuide, /one call per `cwd`.*`symbols` per file.*slice per range/)
    if (hostEnv === 'antigravity') {
      assert.doesNotMatch(codeGuide, /symbol_refs/)
      assert.match(codeGuide, /search for the symbol and its aliases/)
    } else {
      assert.match(codeGuide, /All calls: .*symbol_refs.*def_file.*exclude_tests:true/)
    }
    const hasGuides = hostEnv !== 'antigravity'
    assert.equal('prompts' in client.serverCapabilities, hasGuides)
    assert.equal('resources' in client.serverCapabilities, hasGuides)
    assert.deepEqual(Object.keys(skills).sort(), ['agyrs-code-intel', 'agyrs-edit-shell'])
    if (!hasGuides) {
      assert.deepEqual((await client.listPrompts()).prompts, [])
      assert.deepEqual((await client.request('resources/list', {})).resources, [])
      assert.match(client.instructions, /absolute cwd/)
      assert.match(client.instructions, /analyze.*task_context.*query/)
      assert.equal(client.instructions.includes('full user permissions'), args.length === 0)
      assert.ok(Buffer.byteLength(client.instructions) < 150)
    }
    let combined = ''
    for (const [skill, { text: markdown }] of Object.entries(skills)) {
      assert.ok(markdown?.startsWith('---'), skill)
      const uri = `skill://${skill}/SKILL.md`
      const name = `${skill}-guide`
      if (hasGuides) {
        const resource = (await client.request('resources/read', { uri })).contents[0].text
        const prompt = (await client.getPrompt({ name })).messages[0].content.text
        assert.equal(resource, markdown, `${hostEnv}:${skill}`)
        assert.equal(prompt, markdown.replace(/^---\r?\n[\s\S]*?\r?\n---\r?\n/, '').trim(), `${hostEnv}:${skill}`)
      } else {
        await assert.rejects(client.request('resources/read', { uri }), { code: -32002 })
        await assert.rejects(client.getPrompt({ name }), { code: -32602 })
      }
      combined += `\n${markdown}`
    }
    assert.doesNotMatch(combined, /<!-- agyrs:|-ScrubEnv|-ShellTools/)
    assert.equal(client.instructions.split('agyrs-edit-shell-guide').length - 1, Number(hasGuides))
    for (const pattern of required) assert.match(combined, pattern, hostEnv)
    for (const pattern of forbidden) assert.doesNotMatch(combined, pattern, hostEnv)
  }
})

test('restricted shell guides advertise exactly the selected job and inspection tools', options, async t => {
  const inspect = ['log_read', 'job_wait', 'job_list']
  for (const enabled of [['job_list'], ['log_read', 'job_wait'], inspect, ['job_kill']]) {
    const readOnly = enabled.every(tool => inspect.includes(tool))
    const args = readOnly ? ['--read-only'] : []
    const selection = [...args, '--tools', enabled.join(',')]
    const { client, dir, state } = await connect(t, selection)
    assert.deepEqual((await client.listTools()).tools.map(tool => tool.name), enabled)
    const name = 'agyrs-edit-shell-guide'
    const uri = 'skill://agyrs-edit-shell/SKILL.md'
    const promptEntry = (await client.listPrompts()).prompts.find(p => p.name === name)
    const prompt = await client.getPrompt({ name })
    const metadata = (await client.request('resources/list', {})).resources.find(r => r.uri === uri)
    const resource = (await client.request('resources/read', { uri })).contents[0]
    const body = prompt.messages[0].content.text
    const exported = spawnSync(executable, ['schema', '--skills', ...selection], {
      cwd: dir, env: buildIsolatedEnv(state, { AGYRS_HOST_PROFILE: null }), encoding: 'utf8',
    })
    assert.equal(exported.status, 0, exported.stderr)
    assert.equal(JSON.parse(exported.stdout).skills['agyrs-edit-shell'].text, resource.text)
    assert.match(resource.text, /^---\nname: agyrs-edit-shell\n/)
    assert.equal(body, resource.text.replace(/^---\n[\s\S]*?\n---\n/, '').trim())
    assert.equal(metadata.size, Buffer.byteLength(resource.text))
    assert.equal(metadata._meta.sha256, createHash('sha256').update(resource.text).digest('hex'))
    if (!readOnly) {
      assert.doesNotMatch(client.instructions, /read-only inspection mode/)
      assert.doesNotMatch(body, /read-only mode/)
    }
    for (const tool of [...inspect, 'job_kill']) {
      for (const field of [client.instructions, promptEntry.description, prompt.description, metadata.description, body]) {
        assert.equal(field.includes(tool), enabled.includes(tool), `${enabled}: ${tool} in ${field}`)
      }
    }
  }
})

test('retired job_write returns a migration hint', options, async t => {
  const { client } = await connect(t)
  const retired = await call(client, 'job_write', { job_id: 'unused', stdin: 'x' })
  assert.equal(retired.isError, true)
  assert.match(text(retired), /retired/i)
  assert.match(text(retired), /job_start|exec/)
})

test('default profile exposes 15 model tools, 5 eager, and 2 guides; --profile code --read-only drops edit-shell guide', options, async t => {
  const { client: defaultClient } = await connect(t)
  const listed = (await defaultClient.listTools()).tools
  assert.deepEqual(
    listed.map(tool => tool.name),
    ['batch_search', 'apply_edits', 'quick_outline', 'read_slices', 'checkpoint', 'analyze', 'rename_symbol', 'inspect', 'code_actions', 'trace', 'verify_delta', 'changes', 'exec', 'exec_batch', 'log_read'],
  )
  assert.deepEqual(
    listed.filter(tool => tool._meta?.['anthropic/alwaysLoad'] === true).map(tool => tool.name),
    ['batch_search', 'apply_edits', 'quick_outline', 'read_slices', 'exec'],
  )
  assert.deepEqual(
    (await defaultClient.listPrompts()).prompts.map(p => p.name),
    ['agyrs-code-intel-guide', 'agyrs-edit-shell-guide'],
  )
  assert.deepEqual(
    (await defaultClient.request('resources/list', {})).resources.map(r => r.uri),
    ['skill://agyrs-code-intel/SKILL.md', 'skill://agyrs-edit-shell/SKILL.md'],
  )

  const { client: codeClient } = await connect(t, ['--profile', 'code'])
  const codeTools = (await codeClient.listTools()).tools
  for (const name of ['apply_edits', 'rename_symbol']) {
    const full = listed.find(tool => tool.name === name).inputSchema.properties
    const code = codeTools.find(tool => tool.name === name).inputSchema.properties
    assert.equal(full.verify.type, 'string')
    if (name === 'apply_edits') {
      assert.equal(full.format.type, 'boolean')
      assert.equal(full.preverify.type, 'object')
      assert.equal(full.candidate_id.type, 'string')
    }
    const execFields = ['format', 'preview_format', 'candidate_id']
    assert.deepEqual(Object.keys(code), Object.keys(full).filter(key => !execFields.includes(key) && !key.includes('verify')), name)
  }
  assert.deepEqual(
    (await codeClient.listPrompts()).prompts.map(p => p.name),
    ['agyrs-code-intel-guide', 'agyrs-edit-shell-guide'],
  )

  const { client: roCodeClient } = await connect(t, ['--profile', 'code', '--read-only'])
  const readOnlyTools = (await roCodeClient.listTools()).tools.map(tool => tool.name)
  assert.ok(readOnlyTools.includes('inspect') && !readOnlyTools.includes('code_actions'))
  assert.ok(readOnlyTools.includes('changes'))
  const prompts = await roCodeClient.listPrompts()
  assert.deepEqual(
    prompts.prompts.map(p => p.name),
    ['agyrs-code-intel-guide'],
  )
  await assert.rejects(
    () => roCodeClient.getPrompt({ name: 'agyrs-edit-shell-guide' }),
    err => err.code === -32602,
  )
  const resList = await roCodeClient.request('resources/list', {})
  assert.deepEqual(
    resList.resources.map(r => r.uri),
    ['skill://agyrs-code-intel/SKILL.md'],
  )
  const templates = await roCodeClient.request('resources/templates/list', {})
  assert.deepEqual(templates.resourceTemplates, [])
  await assert.rejects(
    () => roCodeClient.request('resources/read', { uri: 'skill://agyrs-edit-shell/SKILL.md' }),
    err => err.code === -32002,
  )
})
