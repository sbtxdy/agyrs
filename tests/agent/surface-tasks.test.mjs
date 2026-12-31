import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { tasks } from './fixtures.mjs'
import { surfaceTasks } from './surface-tasks.mjs'

const [callers, eta, windows, large, log] = surfaceTasks

test('surface tasks reuse natural fixtures and declare bounded inputs and edit scope', () => {
  assert.deepEqual(surfaceTasks.map(t => t.id), ['callers', 'eta', 'windows_bom', 'large_edit', 'build_log'])
  assert.deepEqual(surfaceTasks.map(t => t.allowed), [[], ['api.js', 'view.js'], ['发布.ps1'], ['routes.toml'], []])
  for (const task of [callers, eta]) {
    assert.deepEqual(task, { ...tasks.find(t => t.id === task.id), allowed: task.allowed })
  }
  for (const task of surfaceTasks) {
    for (const source of Object.values(task.files)) assert.ok(Buffer.byteLength(source) <= 65536)
  }
})

function editChecker(t, task) {
  const cwd = mkdtempSync(join(tmpdir(), 'surface-task-'))
  t.after(() => rmSync(cwd, { recursive: true, force: true }))
  assert.equal(task.check(cwd, ''), false)
  return (source, expected) => {
    writeFileSync(join(cwd, task.allowed[0]), source)
    assert.equal(task.check(cwd, ''), expected)
  }
}

test('Windows edit preserves BOM, CRLF and preview message', t => {
  const check = editChecker(t, windows)
  const fixed = windows.files['发布.ps1'].replace('发布：检查完成', '发布：校验通过')
  check(fixed, true)
  check(fixed.replace(/^\uFEFF/, ''), false)
  check(fixed.replaceAll('\r\n', '\n'), false)
  check(fixed.replace('预览：检查完成', '预览：校验通过'), false)
})

test('only the specified route may change', t => {
  const check = editChecker(t, large)
  const original = large.files['routes.toml']
  assert.ok(original.length > 32768)
  const fixed = original.replace(/\[route\.1437\][^\[]+/, block => block.replace('1500', '4500'))
  check(fixed, true)
  check(original.replace('timeout_ms = 1500', 'timeout_ms = 4500'), false)
  check(original.replaceAll('timeout_ms = 1500', 'timeout_ms = 4500'), false)
})

test('build diagnosis requires the compiler cause on the last line', () => {
  const answer = '{"code":"TS2339","property":"netTotal","file":"src/orders/summary.ts","line":87}'
  assert.ok(log.files['build.log'].length > 32768)
  assert.equal(log.check('', '构建失败\r\n' + answer + '\r\n'), true)
  assert.equal(log.check('', answer.replace('TS2339', '2')), false)
  assert.equal(log.check('', answer + '\nend'), false)
})
