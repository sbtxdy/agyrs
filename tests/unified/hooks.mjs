import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { NativeStdioMcpClient } from '../shell-blackbox/client.mjs'
import { buildIsolatedEnv } from '../sandbox-env.mjs'
import {
  executable, options, call, text, until,
} from './support.mjs'

test('hook-pre-tool, hook-post-tool, and hook-pre-invocation enforce guards, checkpoints, AST notices, and git drift', options, async t => {
  const dir = mkdtempSync(join(tmpdir(), 'agyrs-hooks-e2e-ws-'))
  const state = mkdtempSync(join(tmpdir(), 'agyrs-hooks-e2e-state-'))
  const roDir = join(dir, 'ro')
  const srcDir = join(dir, 'src')
  const gitRefsHeads = join(dir, '.git', 'refs', 'heads')
  mkdirSync(roDir, { recursive: true })
  mkdirSync(srcDir, { recursive: true })
  mkdirSync(gitRefsHeads, { recursive: true })
  const secretFile = join(roDir, 'secret.txt')
  const gitConfig = join(dir, '.git', 'config')
  const libRs = join(srcDir, 'lib.rs')
  writeFileSync(secretFile, 'keep\n')
  writeFileSync(gitConfig, '[core]\n\tbare = false\n')
  writeFileSync(join(dir, '.git', 'HEAD'), 'ref: refs/heads/main\n')
  writeFileSync(join(gitRefsHeads, 'main'), '0000000000000000000000000000000000000001\n')
  writeFileSync(libRs, 'pub fn ok() -> i32 { 1 }\n')

  const client = new NativeStdioMcpClient({ name: 'hooks-e2e', version: '1' })
  t.after(async () => {
    try { await client.close() } finally {
      rmSync(dir, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(state, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
    }
  })

  const isoEnv = buildIsolatedEnv(state, { AGYRS_NO_IPC: '0' })
  await client.connect({
    command: executable,
    args: ['mcp', '--ipc', '--workspace', dir, '--read-only-dir', roDir],
    cwd: dir,
    env: isoEnv,
  })
  const discPath = join(state, 'ipc', `session-${client.proc.pid}.json`)
  await until(() => existsSync(discPath), 5000, 'missing IPC discovery file')

  const warmBeforeEdit = await call(client, 'batch_search', {
    cwd: dir,
    queries: [{ type: 'text', pattern: 'pub fn ok' }],
  })
  assert.equal(Boolean(warmBeforeEdit.isError), false, text(warmBeforeEdit))
  assert.match(text(warmBeforeEdit), /pub fn ok\(\) -> i32 \{ 1 \}/)

  const convId = 'conv-hooks-e2e'
  for (const guardedPath of [secretFile, gitConfig]) {
    const denyOut = spawnSync(executable, ['hook-pre-tool'], {
      cwd: dir,
      env: isoEnv,
      encoding: 'utf8',
      windowsHide: true,
      timeout: 5000,
      input: JSON.stringify({
        toolCall: { id: 'call-deny', name: 'write_file', args: { Path: guardedPath } },
        workspacePaths: [dir],
        conversationId: convId,
      }),
    })
    assert.equal(denyOut.status, 0, denyOut.stderr)
    const denyJson = JSON.parse(denyOut.stdout.trim())
    assert.equal(denyJson.decision, 'deny', `${guardedPath}: ${denyOut.stdout}`)
  }

  const editPayload = JSON.stringify({
    toolCall: { id: 'call-edit-1', name: 'edit_file', args: { Path: libRs } },
    workspacePaths: [dir],
    conversationId: convId,
  })
  const allowOut = spawnSync(executable, ['hook-pre-tool'], {
    cwd: dir, env: isoEnv, encoding: 'utf8', windowsHide: true, timeout: 5000, input: editPayload,
  })
  assert.equal(allowOut.status, 0, allowOut.stderr)
  assert.equal(JSON.parse(allowOut.stdout.trim()).decision, 'allow')
  const hookStateDir = join(state, 'plugin-data', 'hook-state')
  assert.ok(
    readdirSync(hookStateDir).some(name => name.startsWith('pending-') && name.endsWith('.json')),
    'hook-pre-tool must capture pending before-snapshot',
  )

  writeFileSync(libRs, 'pub fn ok() -> i32 {\n')
  const postOut = spawnSync(executable, ['hook-post-tool'], {
    cwd: dir, env: isoEnv, encoding: 'utf8', windowsHide: true, timeout: 5000, input: editPayload,
  })
  assert.equal(postOut.status, 0, postOut.stderr)
  assert.deepEqual(JSON.parse(postOut.stdout.trim()), {})

  const postSearch = await call(client, 'batch_search', {
    cwd: dir,
    queries: [{ type: 'text', pattern: 'pub fn ok' }],
  })
  assert.equal(Boolean(postSearch.isError), false, text(postSearch))
  assert.match(text(postSearch), /pub fn ok\(\) -> i32 \{/)
  assert.doesNotMatch(text(postSearch), /-> i32 \{ 1 \}/)
  const postRead = await call(client, 'read_slices', {
    cwd: dir,
    slices: [{ path: 'src/lib.rs' }],
  })
  assert.equal(Boolean(postRead.isError), false, text(postRead))
  assert.match(text(postRead), /pub fn ok\(\) -> i32 \{/)
  assert.doesNotMatch(text(postRead), /-> i32 \{ 1 \}/)

  const inv1 = spawnSync(executable, ['hook-pre-invocation'], {
    cwd: dir,
    env: isoEnv,
    encoding: 'utf8',
    windowsHide: true,
    timeout: 5000,
    input: JSON.stringify({ invocationNum: 1, workspacePaths: [dir], conversationId: convId }),
  })
  assert.equal(inv1.status, 0, inv1.stderr)
  const inv1Json = JSON.parse(inv1.stdout.trim())
  assert.match(inv1Json.injectSteps?.[0]?.systemMessage?.systemMessage || '', /src\/lib\.rs/)

  const inv1Repeat = spawnSync(executable, ['hook-pre-invocation'], {
    cwd: dir,
    env: isoEnv,
    encoding: 'utf8',
    windowsHide: true,
    timeout: 5000,
    input: JSON.stringify({ invocationNum: 1, workspacePaths: [dir], conversationId: convId }),
  })
  assert.equal(inv1Repeat.status, 0, inv1Repeat.stderr)
  assert.deepEqual(JSON.parse(inv1Repeat.stdout.trim()), {})

  const rbOut = spawnSync(executable, ['checkpoint', '--cwd', dir, '--session-id', convId, 'rollback', 'last'], {
    cwd: dir, env: isoEnv, encoding: 'utf8', windowsHide: true, timeout: 5000,
  })
  assert.equal(rbOut.status, 0, rbOut.stderr)
  assert.equal(readFileSync(libRs, 'utf8'), 'pub fn ok() -> i32 { 1 }\n')

  const driftInput = JSON.stringify({ invocationNum: 0, workspacePaths: [dir], conversationId: 'conv-drift-e2e' })
  const driftSeed = spawnSync(executable, ['hook-pre-invocation'], {
    cwd: dir, env: isoEnv, encoding: 'utf8', windowsHide: true, timeout: 5000, input: driftInput,
  })
  assert.equal(driftSeed.status, 0, driftSeed.stderr)
  assert.deepEqual(JSON.parse(driftSeed.stdout.trim()), {})

  writeFileSync(join(gitRefsHeads, 'main'), '0000000000000000000000000000000000000002\n')
  writeFileSync(libRs, 'pub fn drifted_after_git() -> i32 { 2 }\n')
  writeFileSync(join(srcDir, 'drifted.rs'), 'pub fn drifted_extra_file() -> i32 { 3 }\n')
  const driftHit = spawnSync(executable, ['hook-pre-invocation'], {
    cwd: dir, env: isoEnv, encoding: 'utf8', windowsHide: true, timeout: 5000, input: driftInput,
  })
  assert.equal(driftHit.status, 0, driftHit.stderr)
  const driftJson = JSON.parse(driftHit.stdout.trim())
  assert.match(
    driftJson.injectSteps?.[0]?.systemMessage?.systemMessage || '',
    /External git\/workspace state changed/,
  )

  const driftSearch = await call(client, 'batch_search', {
    cwd: dir,
    queries: [
      { type: 'text', pattern: 'drifted_after_git' },
      { type: 'text', pattern: 'drifted_extra_file' },
    ],
  })
  assert.equal(Boolean(driftSearch.isError), false, text(driftSearch))
  assert.match(text(driftSearch), /drifted_after_git/)
  assert.match(text(driftSearch), /drifted_extra_file/)
  const driftRead = await call(client, 'read_slices', {
    cwd: dir,
    slices: [{ path: 'src/lib.rs' }],
  })
  assert.equal(Boolean(driftRead.isError), false, text(driftRead))
  assert.match(text(driftRead), /drifted_after_git/)

  // Verify PreInvocation announces all safe multi-root workspace paths `[repoA, repoB]`.
  const decoyDir = mkdtempSync(join(tmpdir(), 'agyrs-hooks-multi-decoy-'))
  const repoA = mkdtempSync(join(tmpdir(), 'agyrs-hooks-multi-a-'))
  const repoB = mkdtempSync(join(tmpdir(), 'agyrs-hooks-multi-b-'))
  const multiState = mkdtempSync(join(tmpdir(), 'agyrs-hooks-multi-state-'))
  writeFileSync(join(repoA, 'a.rs'), 'pub fn multi_root_alpha() -> i32 { 10 }\n')
  writeFileSync(join(repoB, 'b.rs'), 'pub fn multi_root_beta() -> i32 { 20 }\n')
  const multiClient = new NativeStdioMcpClient({ name: 'hooks-multi-root-e2e', version: '1' })
  t.after(async () => {
    try { await multiClient.close() } finally {
      rmSync(decoyDir, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(repoA, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(repoB, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
      rmSync(multiState, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
    }
  })
  const multiEnv = buildIsolatedEnv(multiState, { AGYRS_NO_IPC: '0' })
  await multiClient.connect({
    command: executable,
    args: ['mcp', '--ipc'],
    cwd: decoyDir,
    env: multiEnv,
  })
  const multiDiscPath = join(multiState, 'ipc', `session-${multiClient.proc.pid}.json`)
  await until(() => existsSync(multiDiscPath), 5000, 'missing multi-root IPC discovery file')

  const multiPreInv = spawnSync(executable, ['hook-pre-invocation'], {
    cwd: repoA,
    env: multiEnv,
    encoding: 'utf8',
    windowsHide: true,
    timeout: 5000,
    input: JSON.stringify({
      invocationNum: 0,
      workspacePaths: [repoA, repoB],
      conversationId: 'conv-multi-root-e2e',
    }),
  })
  assert.equal(multiPreInv.status, 0, multiPreInv.stderr)
  assert.deepEqual(JSON.parse(multiPreInv.stdout.trim()), {})

  const normA = realpathSync.native(repoA).toLowerCase()
  const normB = realpathSync.native(repoB).toLowerCase()
  await until(() => {
    if (!existsSync(multiDiscPath)) return false
    try {
      const rec = JSON.parse(readFileSync(multiDiscPath, 'utf8'))
      if (!rec.roots_verified || !Array.isArray(rec.roots)) return false
      const normRoots = rec.roots.map(r => realpathSync.native(r).toLowerCase())
      return normRoots.includes(normA) && normRoots.includes(normB)
    } catch {
      return false
    }
  }, 5000, 'PreInvocation must announce both workspace roots [repoA, repoB] to resident MCP server')
  const multiSearchA = await call(multiClient, 'batch_search', {
    cwd: repoA,
    queries: [{ type: 'text', pattern: 'multi_root_alpha' }],
  })
  assert.equal(Boolean(multiSearchA.isError), false, text(multiSearchA))
  assert.match(text(multiSearchA), /multi_root_alpha/)
  const multiSearchB = await call(multiClient, 'batch_search', {
    cwd: repoB,
    queries: [{ type: 'text', pattern: 'multi_root_beta' }],
  })
  assert.equal(Boolean(multiSearchB.isError), false, text(multiSearchB))
  assert.match(text(multiSearchB), /multi_root_beta/)
})
