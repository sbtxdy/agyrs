// Run with node tests/phase1-history.mjs. AGYRS_UNIFIED_BIN selects the current engine.
// Historical queries use fresh parent archives. Post-fix regressions use a pinned commit archive.
// --diagnostics builds a release libtest probe. Each case gets two in-process
// timings and one independent, snapshot-local file search after the MCP calls.
import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { parseArgs } from 'node:util'
import { buildProbe, scoreDiagnostics, summarizeDiagnostics } from './phase1-diagnostics.mjs'
import { findDeclarationLine, scoreRanking, summarizeRanking } from './phase1-ranking.mjs'
import { buildIsolatedEnv } from './sandbox-env.mjs'
import { NativeStdioMcpClient, toolText } from './shell-blackbox/client.mjs'

const root = fileURLToPath(new URL('../', import.meta.url))
const { values: { diagnostics } } = parseArgs({ options: { diagnostics: { type: 'boolean' } } })
const executable = resolve(process.env.AGYRS_UNIFIED_BIN || join(root, 'target', diagnostics ? 'release' : 'drill', 'agyrs.exe'))
const host = process.env.AGYRS_REPLAY_HOST || 'generic'
const wireLimit = 9800
const jsonBytes = value => Buffer.byteLength(JSON.stringify(value))
const baseEnv = Object.fromEntries(Object.entries(process.env).filter(([key]) => !/^(AGYRS_|GIT_|NODE_OPTIONS$)/i.test(key)))

// Each required path is paired with a line fragment added by the named fix. For a mixed
// commit the oracle covers only the particular behavior described in the query.
const cases = [
  ['8d0f429', 'analysis', '修复 dep_graph 工作区根路径大小写', { 'analyze/dep_graph/mod': 'canon_root.join(p)' }],
  ['592b31b', 'analysis', '规范化 worktree evidence 的根目录', { 'analyze/diff_impact/odb/evidence': 'head_tree(&root, &expired)' }],
  ['7918491', 'analysis', 'task context port wait 匹配到了 import 和 await', { 'analyze/task_context/rank': 'bounded_term_pattern(word)' }],
  ['e449dd6', 'analysis', '改进任务定位对中文端口等待的匹配', { 'analyze/task_context/rank': '"端口", "port"' }],
  ['8e12c75', 'edits', '禁止多行 whitespace fallback 匹配标识符后缀', { 'edits/plan/matcher': 'is_some_and(is_ident_char)' }],
  ['cde35c2', 'edits', '保护活动 checkpoint session 避免过期清理', { 'edits/journal/storage': 'SESSION_LEASE' }],
  ['4492544', 'shell', '关闭执行服务时等待后台启动注册', {
    'shell/session/background': 'service.start_background(', 'shell/session/service': 'background_launches:',
  }],
  ['4bb7f61', 'shell', '限制首轮 port probe 等待时间', { 'shell/jobs/port_wait': 'start + Duration::from_millis(CONNECT_TIMEOUT_MS)' }],
  ['089b0b8', 'host', 'SessionStart 快照区分失败检查和根因', { 'snapshot/lib': 'root cause unknown' }],
  ['a644af0', 'host', '按宿主渲染 skill guide', { 'app/guides': 'HostKind::Antigravity', 'app/session': 'self.shell.host_profile().kind' }],
  ['68ab586', 'analysis', '中文修改请求保留弱匹配结果', { 'analyze/task_context/rank': 'let mut gap = missing' }],
  ['1ef3b46', 'reading', 'read_slices history 保留近期使用的版本', { 'outline/slices/history': 'history.remove(index)' }],
  ['78ea801', 'shell', '修复 log_read 压缩后的分页偏移', { 'shell/jobs/read': 'struct ReadResume', 'shell/jobs/read_pages': 'body.resume.stdout' }],
  ['3ed51ba', 'edits', '拒绝 end_target 与 insert 同时传入', { 'edits/parse/hunk_parse': 'if end_target.is_some()' }],
  ['aab8986', 'lsp', '避免回收正在使用的 LSP server', { 'lsp/manager': 'struct SlotUseGuard' }],
  ['8a3eadd', 'reading', '支持 Cargo.toml 开头的 BOM', { 'core/toml': 'raw.strip_prefix' }],
  ['869b150', 'reading', '修复 Windows 子目录 indexed glob 路径拼写', {
    'search/parse/types': 'fn relative_prefix_with_index', 'search/scan/indexed_glob': 'relative_prefix_with_index(base_cwd',
  }],
  ['59b1ea7', 'shell', '说明 exec_batch pwsh 的 FILE 环境变量用法', { 'shell/shared/schemas': '$env:FILE_<id>' }],
  ['b3dd5b0', 'host', '服务退出前有界等待 sweep_orphan_tx_dirs', { 'app/session': 'if let Some(handle) = checkpoint_sweep' }],
  ['c384f32', 'analysis', 'pack_context 复用缓存前校验磁盘内容', { 'analyze/pack/collect': 'read_current_text(&abs, MAX_PACK_FILE_BYTES, cached)' }],
  ['0be52ca', 'lsp', 'WorkspaceEdit 按顺序处理改名和重建', { 'lsp/edit_plan': 'impl PendingEditState' }],
  ['f741c17', 'shell', '日志行选择需要一致的 EOF 与字节快照', { 'shell/output/log_lines': 'channel.finish_and_total_bytes()' }],
  ['35e74d5', 'edits', '限制平坦文本 patch 锚点作用范围', { 'edits/plan/anchor_scope': 'FLAT_ANCHOR_RADIUS' }],
  ['80b17d7', 'host', 'PreInvocation 重发工作区直到收到会话确认', { 'mcp/hooks/mod': 'SessionAnnounceMarker', 'mcp/ipc/client': 'struct SessionAck' }],
  ['27c9744', 'host', 'IPC 超长帧应立即报错', { 'mcp/ipc/mod': '.take(max_bytes.saturating_add(1) as u64)' }],
  ['80d540c', 'edits', 'checkpoint scope 并发初始化只执行一次', { 'edits/journal/registry': 'type SessionSlot = OnceLock' }],
  ['90bd4d2', 'edits', '跨进程限制检查点周期清理', { 'edits/journal/storage': 'claim_cross_process_sweep' }],
  ['e1f0fef', 'host', '统一会话恢复 shell 握手说明', { 'app/guides': 'fn shell_instructions_for', 'app/session': 'crate::guides::shell_instructions_for(' }],
  ['d107e6b', 'host', '拒绝重复 Content-Length 请求头', { 'core/mcp_proto/framing': 'Duplicate Content-Length header' }],
  ['acbe7c1', 'edits', 'checkpoint timeline 绑定撤回目标到选定事务', { 'edits/journal/inspect': 'rollback_target: format!', 'app/ui_dispatch': 'tx.rollback_target' }],
]

// Original first queries from the five paired host repairs. Score these separately
// from the development and holdout sets under the same first-page byte limit.
// [added marker, parent function] pins the implementation. A null function marks
// an import-only change that counts towards file recall alone.
const repairQueries = [
  ['8a3eaddd', 'reading', 'Cargo TOML manifest parser package name BOM UTF-8', {
    'core/toml': ['raw.strip_prefix', 'parse_cargo_toml_str'],
  }],
  ['d107e6b7', 'host', '修复 MCP Content-Length 重复头读取 InvalidHeader', {
    'core/mcp_proto/framing': ['Duplicate Content-Length header', 'read_content_length_frame'],
  }],
  ['8e12c75d', 'edits', 'multiline text editing trailing whitespace fallback suffix match replace_all', {
    'edits/plan/matcher': ['is_some_and(is_ident_char)', 'match_trailing_ws_fallback'],
    'edits/plan/anchored': ['is_ident_char,', null],
  }],
  ['295aaae9', 'reading', 'PowerShell syntax checker false positives for -cin -iin -cnotin -inotin operands line snippets', {
    'outline/ts/syntax': ['normalize_powershell_missing_comparison_ops(clean)', 'check_syntax'],
  }],
  ['3ed51ba3', 'edits', 'Fix range editing end_line choosing later duplicate end anchor, and reject end_target combined with insert regex:true replace_all:true before any writes best_effort batch', {
    'edits/parse/hunk_parse': ['if end_target.is_some()', 'normalize_edit_hunk'],
    'edits/plan/anchored': ['matches_anchor_at_row(&doc, end + 1 - e_len', 'match_anchored_range_hunk'],
  }],
]

// Keep these examples out of ranking and budget tuning. Their scores are always separate.
const holdout = [
  ['3bb8734', 'lsp', '忽略旧版本诊断并回收取消的启动进程', { 'lsp/client': 'diagnostics_floor:', 'lsp/transport': 'fn diagnostic_sequence' }],
  ['56ce1ce', 'reading', 'read_slices 续读保留 encoding', { 'outline/slices/render': 'pub encoded_source:', 'outline/slices/request': 'encoding: Option<(RequestedEncoding, String)>' }],
  ['151f87b', 'shell', 'DAG 下游需要完整 stdout 原始输出', { 'shell/session/foreground': 'capture_dag_stdout_if_needed', 'shell/session/batch': 'pub raw_file:' }],
  ['7cf6d69', 'reading', '目录索引有不可达目录时回退遍历', { 'outline/dir_scan': '|| state.unreachable_dirs > 0' }],
  ['7b0d5f0', 'shell', 'inline verify 降低 WindowsApps 的 Python 优先级', { 'shell/session/inline_verify': 'probe_real_python_dir_for_env(' }],
]

// The published crate contains the fix and its regression test, but no parent tree.
// Report it as a separate source-localization task with its own denominator.
const external = [
  ['bytes#839', 'reading', 'try_get_int_le', {
    'src/buf/buf_impl.rs': 'Ok(sign_extend(self.try_get_uint_le(nbytes)?, nbytes))',
    'tests/test_buf.rs': 'assert_eq!(le.try_get_int_le(3), Ok(-1));',
  }],
]

// Isolate rewrites from the original 30/5/1 denominators. The normalizer was
// introduced by this fix, so only check_syntax is a valid parent-tree target.
const rewrites = [
  '修复 PowerShell -cin -cnotin 语法检查',
  '修复 PowerShell -cin -cnotin syntax check',
  'fix PowerShell -cin -cnotin syntax check',
  '修复 PowerShell 比较运算符语法误报',
]
const powershellHistory = rewrites.map(query => [
  '295aaae9', 'rewrite', query, { 'outline/ts/syntax': 'normalize_powershell_missing_comparison_ops(clean)' }, 'check_syntax',
])
const normalizer = 'normalize_powershell_missing_comparison_ops'
// Pin the post-fix tree so regression queries in this repo cannot self-contaminate BM25 or drift.
const current = [
  ...rewrites.map(query => ['rewrite', query]),
  ['literal', '修复 PowerShell cin cnotin 语法检查'],
  ['literal', '修复 PowerShell cin cnotin syntax check'],
  ['literal', '-cnotin'],
  ['identifier', normalizer],
  // Vary only the final term. In the original function, check occurs in checked_sub.
  ...['syntax', 'check', 'checked', 'checking'].map(term => ['substring', '修复 PowerShell -cin -cnotin ' + term]),
].map(([category, query]) => [
  '7fb10723', category, query, { 'outline/ts/syntax': `fn ${normalizer}(` }, normalizer,
])

function run(command, args, cwd, env, input) {
  const result = spawnSync(command, args, { cwd, env, input, windowsHide: true, maxBuffer: 64 << 20, timeout: 30000 })
  assert.ifError(result.error)
  assert.equal(result.status, 0, `${command}: ${result.stderr}`)
  return result.stdout
}

function snapshot(fix, expected, cwd, env) {
  const git = (...args) => run('git', args, root, env)
  const [commit, parent, title] = git('show', '-s', '--format=%H%x00%P%x00%s', fix).toString().trim().split('\0')
  assert.match(parent, /^[a-f0-9]{40}$/)
  const archive = git('-c', 'core.autocrlf=false', 'archive', '--format=tar', parent)
  run('tar', ['-xf', '-'], cwd, env, archive)
  const proof = []
  for (const [key, change] of Object.entries(expected)) {
    const [marker, symbol] = Array.isArray(change) ? change : [change]
    const path = `crates/agyrs-${key.replace('/', '/src/')}.rs`
    const patch = git('diff', '--full-index', '--no-ext-diff', '-U0', parent, commit, '--', path).toString()
    const bytes = readFileSync(join(cwd, path))
    const blob = createHash('sha1').update(`blob ${bytes.length}\0`).update(bytes).digest('hex')
    assert.ok(patch.includes(`index ${blob}..`), `Parent blob mismatch for ${path}`)
    const added = patch.split('\n').find(line => line.startsWith('+') && line.includes(marker))
    assert.ok(added, `Missing expected change in ${path}: ${marker}`)
    proof.push({ path, parentBlob: blob, addedLine: added.slice(1).trim(), symbol })
  }
  return { commit, parent, title, proof }
}

function commitSnapshot(ref, expected, cwd, env) {
  const git = (...args) => run('git', args, root, env)
  const [commit, parent, title] = git('show', '-s', '--format=%H%x00%P%x00%s', ref).toString().trim().split('\0')
  assert.match(commit, /^[a-f0-9]{40}$/)
  const archive = git('-c', 'core.autocrlf=false', 'archive', '--format=tar', commit)
  run('tar', ['-xf', '-'], cwd, env, archive)
  const proof = []
  for (const [key, marker] of Object.entries(expected)) {
    const path = `crates/agyrs-${key.replace('/', '/src/')}.rs`
    const bytes = readFileSync(join(cwd, path))
    const blob = createHash('sha1').update(`blob ${bytes.length}\0`).update(bytes).digest('hex')
    const line = bytes.toString('utf8').split(/\r?\n/).find(row => row.includes(marker))
    assert.ok(line, `Missing expected line in ${path}: ${marker}`)
    proof.push({ path, blob, line: line.trim() })
  }
  return { commit, parent: parent || null, title, proof }
}

function dependencySnapshot(expected, cwd, env) {
  const metadata = run('cargo', ['metadata', '--format-version=1', '--offline', '--locked'], root, env)
  const dependency = JSON.parse(metadata).packages.find(pkg => pkg.name === 'bytes' && pkg.version === '1.12.2')
  assert.ok(dependency, 'Offline bytes 1.12.2 source is required for the external fixture')
  cpSync(dirname(dependency.manifest_path), cwd, { recursive: true })
  const commit = JSON.parse(readFileSync(join(cwd, '.cargo_vcs_info.json'))).git.sha1
  assert.equal(commit, '67edc2b999d669eb4f471aff576e213dbcb58871')
  const title = readFileSync(join(cwd, 'CHANGELOG.md'), 'utf8').split(/\r?\n/).find(line => line.includes('(#839)'))
  assert.ok(title?.includes('try_get_int_le'))
  const proof = Object.entries(expected).map(([path, marker]) => {
    const lines = readFileSync(join(cwd, path), 'utf8').split(/\r?\n/)
    const index = lines.findIndex(line => line.includes(marker))
    assert.ok(index >= 0, `Missing upstream regression evidence in ${path}`)
    return { path, line: index + 1, source: lines[index].trim() }
  })
  return { commit, parent: null, title, version: dependency.version, repository: dependency.repository, proof }
}

function rankingTargets(cwd, proof, defaultSymbol) {
  // The external test is part of file recall, but only implementation files can earn a rank.
  return proof.filter(entry => !entry.path.startsWith('tests/')).map(entry => {
    const lines = readFileSync(join(cwd, entry.path), 'utf8').split(/\r?\n/)
    const { symbol = defaultSymbol } = entry
    if (symbol) {
      const declarationLine = findDeclarationLine(lines, symbol)
      assert.ok(declarationLine, `Missing expected function ${symbol} in ${entry.path}`)
      Object.assign(entry, { symbol, declarationLine })
    }
    return { ...entry, lines }
  })
}

async function queryOnce(client, query, proof, targets, temperature) {
  const id = client.nextId
  const params = { name: 'analyze', arguments: { action: 'task_context', query } }
  const started = performance.now()
  const result = await client.callTool(params)
  const elapsedMs = Math.round(performance.now() - started)
  const requestBytes = jsonBytes({ jsonrpc: '2.0', id, method: 'tools/call', params })
  const responseBytes = jsonBytes({ jsonrpc: '2.0', id, result })
  const metadata = result.structuredContent ?? {}
  const text = toolText(result)
  assert.ok(!result.isError, text)
  assert.ok(responseBytes <= wireLimit, `Response exceeded ${wireLimit} B`)
  const seen = new Set()
  let lineBytes = 0
  let repeatedLineBytes = 0
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.replace(/^\s*>?\d+(?:[:\-]|\s+\|)/u, '').trim()
    if (!line) continue
    lineBytes += Buffer.byteLength(line)
    if (seen.has(line)) repeatedLineBytes += Buffer.byteLength(line)
    seen.add(line)
  }
  const hits = [...text.matchAll(/^(?:\[weak match; missing: .*?\] )?((?:crates|src|tests)\/[^:\r\n]+\.rs):\d+/gm)].map(hit => hit[1])
  const missing = proof.map(entry => entry.path).filter(path => !hits.includes(path))
  const viewRev = text.match(/\[view_rev:([0-9a-f.]+)\]/)?.[1] ?? null
  const normalizedResult = viewRev
    ? JSON.stringify(result).replaceAll(viewRev, '[view_rev]')
    : JSON.stringify(result)
  const responseFingerprint = createHash('sha256').update(normalizedResult).digest('hex')
  return {
    temperature, viewRev, responseFingerprint, complete: metadata.complete ?? null,
    hits: [...new Set(hits)], missing, required: proof.length, recalled: proof.length - missing.length,
    scanComplete: metadata.scan_complete ?? null, resultsOmitted: metadata.results_omitted ?? null,
    reasons: metadata.reasons ?? [],
    ...scoreRanking(text, metadata, targets),
    calls: 1, contextBytes: jsonBytes(params) + jsonBytes(result), requestBytes, responseBytes,
    repeatedLineBytes, lineBytes, elapsedMs, hostTokens: null,
  }
}

async function replay([fix, category, query, expected, symbol], group) {
  const state = mkdtempSync(join(realpathSync.native(tmpdir()), 'agyrs-history-'))
  const cwd = join(state, 'repo')
  const client = new NativeStdioMcpClient({ name: 'phase1-history', version: '1' }, { timeoutMs: 30000 })
  const result = { group, fix, category, query, runs: [] }
  try {
    mkdirSync(cwd)
    const env = buildIsolatedEnv(state, {
      AGYRS_HOST_PROFILE: host, AGYRS_MAX_INLINE_BYTES: String(wireLimit), AGYRS_LSP_DISABLE: '1',
      AGYRS_HOT_RELOAD: '0', AGYRS_INDEX_DISK_CACHE: '0', GIT_CONFIG_NOSYSTEM: '1', GIT_CONFIG_GLOBAL: join(state, 'gitconfig'),
    }, baseEnv)
    if (group === 'current') Object.assign(result, commitSnapshot(fix, expected, cwd, env))
    else if (group === 'external') Object.assign(result, dependencySnapshot(expected, cwd, env))
    else Object.assign(result, snapshot(fix, expected, cwd, env))
    const targets = rankingTargets(cwd, result.proof, symbol)
    await client.connect({ command: executable, args: ['mcp', '--workspace', cwd, '--profile', 'code', '--read-only'], cwd, env })
    const { tools } = await client.listTools()
    result.eagerSchemaBytes = tools.filter(tool => tool._meta?.['anthropic/alwaysLoad']).reduce((total, tool) => total + jsonBytes(tool), 0)
    result.instructionBytes = Buffer.byteLength(client.instructions || '')
    for (const temperature of ['cold', 'warm']) {
      result.runs.push(await queryOnce(client, query, result.proof, targets, temperature))
    }
    const [cold, warm] = result.runs
    result.stableView = cold.viewRev && warm.viewRev ? cold.viewRev === warm.viewRev : null
    result.stableResult = cold.responseFingerprint === warm.responseFingerprint
    if (probe) {
      await client.close()
      const output = run(probe, [
        '--exact', 'task_context::profile_tests::profile_query', '--ignored', '--nocapture', '--test-threads=1',
      ], cwd, { ...env, AGYRS_TEST_QUERY: query })
      result.diagnostics = scoreDiagnostics(output.toString('utf8'), result.runs, targets)
    }
  } catch (error) {
    result.failure = error.message
  } finally {
    try { await client.close() } finally {
      assert.equal(realpathSync.native(state), state)
      rmSync(state, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
    }
  }
  return result
}

// File hits include ranked comments. The stricter rank still requires code evidence.
function ratioOfFileHits(runs) {
  const hits = runs.filter(row => row.implementation.some(candidate => candidate.evidence))
  return runs.length ? hits.length / runs.length : null
}

function summarize(runs) {
  const total = key => runs.reduce((sum, row) => sum + row[key], 0)
  const required = total('required')
  const lineBytes = total('lineBytes')
  return {
    calls: total('calls'), contextBytes: total('contextBytes'), requestBytes: total('requestBytes'), responseBytes: total('responseBytes'),
    repeatedContentRatio: lineBytes ? total('repeatedLineBytes') / lineBytes : null,
    elapsedMs: total('elapsedMs'), hostTokens: null, required, recalled: total('recalled'),
    pathRecall: required ? total('recalled') / required : null,
    fileHitAt3: ratioOfFileHits(runs),
    ...summarizeRanking(runs),
    allRequired: runs.filter(row => !row.missing.length).length,
    incomplete: runs.filter(row => row.complete === false).length,
  }
}

assert.ok(existsSync(executable), `Build the worktree binary or set AGYRS_UNIFIED_BIN: ${executable}`)
assert.ok(['generic', 'codex', 'antigravity'].includes(host))
const probe = diagnostics ? buildProbe(root) : null
const results = []
for (const [group, fixtures] of Object.entries({ development: cases, holdout, external, powershellHistory, current, repairQueries })) {
  for (const fixture of fixtures) results.push(await replay(fixture, group))
}
const runs = results.flatMap(task => task.runs.map(row => ({ ...row, group: task.group, category: task.category })))
function aggregate(groupBy) {
  const groups = Object.groupBy(runs, groupBy)
  return Object.fromEntries(Object.entries(groups).map(([group, rows]) => [group, summarize(rows)]))
}
const failures = results.filter(task => task.failure)
console.log(JSON.stringify({
  executable, host, wireLimit, profile: 'code --read-only', task: 'task_context first-page localization',
  modelReplay: null, fullPrefixBytes: null, failedFixtures: failures.length,
  stableViews: results.filter(task => task.stableView === true).length,
  stableResults: results.filter(task => task.stableResult === true).length,
  summary: aggregate(row => `${row.group}/${row.temperature}`),
  diagnostics: probe ? summarizeDiagnostics(results) : undefined,
  byCategory: aggregate(row => `${row.group}/${row.category}/${row.temperature}`),
  results,
}, null, 2))
// Ranking misses are measurement results. Unverifiable inputs or protocol errors invalidate the run.
if (failures.length) process.exitCode = 1
