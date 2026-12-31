import test from 'node:test'
import assert from 'node:assert/strict'
import { verifyRepositoryTask } from './repositories.mjs'
import { tsTasks } from './ts-tasks.mjs'
import { rgTasks } from './rg-tasks.mjs'

const commit = 'c63de15a992d37f0d6cec03ac7631872838602cb'

test('repository replay checks every file, including the large checker, without running submitted code', () => {
  const task = tsTasks.find(t => t.allowed.length)
  const before = Object.fromEntries(task.allowed.map(name => [name, 'old']))
  before['src/compiler/parser.ts'] = 'unchanged'
  const edits = Object.fromEntries(task.allowed.map(name => [name, 'new']))
  const after = { ...before, ...edits }
  const repo = { commit, edits: { [task.id]: edits } }
  const verify = result => verifyRepositoryTask(task, repo, before, result)
  assert.equal(verify(after), true)
  assert.equal(verify({ ...after, 'src/compiler/checker.ts': 'old' }), false)
  assert.equal(verify({ ...after, 'src/compiler/parser.ts': 'modified' }), false)
  assert.equal(verify({ ...after, 'extra.ts': null }), false)
  assert.throws(() => verifyRepositoryTask(task, { ...repo, commit: 'other' }, before, after), /revision/)
  assert.throws(() => verifyRepositoryTask(task, { commit, edits: {} }, before, after), /Missing expected/)
})

test('even correct repository answers fail on an unexpected write', () => {
  const task = rgTasks.find(t => !t.allowed.length)
  const repo = { commit: '4649aa9700619f94cf9c66876e9549d83420e16c', edits: {} }
  const answer = '["CountMatches",["Convert","642f7800330d0a",0],["Quit","",1],["None","642f78003400",0]]'
  assert.ok(verifyRepositoryTask(task, repo, {}, {}, answer))
  assert.equal(verifyRepositoryTask(task, repo, {}, { 'output.txt': 'hash' }, answer), false)
})
