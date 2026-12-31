import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { join } from 'node:path'
import { isDeepStrictEqual } from 'node:util'

const revisions = {
  ts: { commit: 'c63de15a992d37f0d6cec03ac7631872838602cb', paths: ['src', 'LICENSE.txt', 'README.md', 'package.json'] },
  rg: { commit: '4649aa9700619f94cf9c66876e9549d83420e16c',
    paths: ['crates', 'tests', 'Cargo.toml', 'Cargo.lock', 'README.md', 'LICENSE-MIT', 'UNLICENSE'] },
}

const hash = value => createHash('sha256').update(value).digest('hex')
const hashes = files => Object.fromEntries(Object.entries(files).map(([path, bytes]) => [path, hash(bytes)]))

// Read only the pinned Git objects. Ignore working trees, CRLF filters, untracked files and local hooks.
function blobs(cwd, { commit, paths }) {
  const git = (args, input) => execFileSync('git', ['--no-replace-objects', ...args], {
    cwd, input, maxBuffer: 64 * 1024 * 1024, windowsHide: true,
  })
  const list = git(['ls-tree', '-rz', commit, '--', ...paths]).toString().split('\0').filter(Boolean)
  const entries = list.map(line => {
    const match = /^100(?:644|755) blob ([0-9a-f]+)\t(.+)$/.exec(line)
    if (!match || match[2].split('/').some(part => !part || part.startsWith('.git') || part === '..' || /[\\:]/.test(part))) {
      throw new Error('Unexpected repository entry ' + line)
    }
    return { id: match[1], path: match[2] }
  })
  const batch = git(['cat-file', '--batch'], entries.map(e => e.id + '\n').join(''))
  const files = Object.create(null)
  let offset = 0
  for (const { id, path } of entries) {
    const end = batch.indexOf(10, offset)
    const [name, type, length] = batch.toString('ascii', offset, end).split(' ')
    const size = Number(length)
    if (name !== id || type !== 'blob' || !Number.isSafeInteger(size) || size < 0 || size > 4 * 1024 * 1024 ||
        batch[end + 1 + size] !== 10) throw new Error('Invalid source blob ' + path)
    files[path] = batch.subarray(end + 1, end + 1 + size)
    offset = end + size + 2
  }
  if (!entries.length || offset !== batch.length) throw new Error('Incomplete source snapshot')
  return files
}

export function repositoryInputs(root, tasks) {
  const files = {}
  const repositories = {}
  for (const [id, repo] of Object.entries(revisions)) {
    const sources = blobs(join(root, id), repo)
    files[id] = sources
    const source = hashes(sources)
    const edits = {}
    for (const task of tasks.filter(t => t.repo === id && t.allowed.length)) {
      const original = Object.fromEntries(task.allowed.map(key => [key, sources[key].toString('utf8')]))
      const expected = hashes(task.expected(original))
      if (!isDeepStrictEqual(Object.keys(expected).sort(), [...task.allowed].sort()) ||
          task.allowed.some(path => expected[path] === source[path])) throw new Error('Invalid edit fixture ' + task.id)
      edits[task.id] = expected
    }
    repositories[id] = { ...repo, source, edits }
  }
  return { files, repositories }
}

export function verifyRepositoryTask(task, repository, before, after, answer) {
  if (!repository || repository.commit !== revisions[task.repo]?.commit) throw new Error('Wrong repository revision')
  const edits = repository.edits[task.id] ?? {}
  if (!isDeepStrictEqual(Object.keys(edits).sort(), [...task.allowed].sort())) throw new Error('Missing expected edits')
  return isDeepStrictEqual(after, { ...before, ...edits }) && (task.allowed.length > 0 || task.check(answer))
}
