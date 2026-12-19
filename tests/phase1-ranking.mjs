import assert from 'node:assert/strict'

const COMMENT_LINE = /^\s*(?:\/\/|\/\*|\*(?:\s|$|\/)|#(?![\[!])|--\s|"""|''')/

export function findDeclarationLine(lines, symbol) {
  const escaped = symbol.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
  const declaration = new RegExp(
    `^\\s*(?:(?:pub(?:\\([^)]*\\))?|export|default|const|async|unsafe|extern(?:\\s+"[^"]*")?)\\s+)*(?:fn|function|def|func)\\s+${escaped}\\s*(?:<|\\(|\\{|$)`
  )
  return lines.findIndex(line => declaration.test(line)) + 1
}

// Use the verified source line. The excerpt can lose a comment prefix to clipping.
function classify(row, target, body) {
  const source = target.lines[row.line - 1]
  assert.ok(source !== undefined, `Invalid location ${row.path}:${row.line}`)
  if (!source.trim() || (row.line === 1 && body.startsWith(`${row.path} [co-occurrence:`))) return 'path_only'
  if (COMMENT_LINE.test(source)) return 'comment'
  if (target.symbol === null) return 'path_only'
  if (!target.symbol || row.line === target.declarationLine) return 'hit'
  if (!row.owner) return 'unconfirmed_symbol'
  return row.owner === target.symbol && row.ownerLine === target.declarationLine ? 'hit' : 'other_symbol'
}

// Positions include every language and weak matches. A caller or a test must never
// take a rank, even if the target appears in its path, excerpt or co-occurrence tag.
export function scoreRanking(text, metadata, targets) {
  if (metadata.complete) assert.match(text, /^## Implementation\r?$/m)
  const implementation = []
  const clues = []
  let section
  for (const line of text.split(/\r?\n/)) {
    if (line.startsWith('## ')) {
      section = line.slice(3)
      continue
    }
    if (section !== 'Implementation' && section !== 'Local clues') continue
    const location = line.replace(/^\[weak match; missing: .*?\] /, '')
    const match = /^([^:]+):(\d+)  (?:((?!\/\/|\/\*|\* |#|…|\().+?) \(L(\d+)\)  )?(.*)$/.exec(location)
    if (section === 'Local clues') {
      const path = match?.[1] ?? /^(.+) \(path only\)$/.exec(location)?.[1]
      if (targets.some(target => target.path === path)) clues.push(path)
      continue
    }
    if (!match || implementation.length === 3) continue
    const row = { path: match[1], line: Number(match[2]) }
    if (match[3]) {
      row.owner = match[3]
      row.ownerLine = Number(match[4])
    }
    const target = targets.find(entry => entry.path === row.path)
    if (target) row.evidence = classify(row, target, match[5])
    implementation.push(row)
  }

  const rank = implementation.findIndex(row => row.evidence === 'hit') + 1 || null
  const missReasons = new Set()
  if (rank === null) {
    // These signals can coexist. The public report cannot tell a fourth-place
    // candidate from one that never entered the candidate set.
    if (metadata.scan_complete === false || metadata.reasons?.includes('incomplete_scan')) missReasons.add('incomplete_scan')
    if (metadata.reasons?.includes('output_budget')) missReasons.add('output_budget')
    else if (metadata.results_omitted) missReasons.add('results_omitted')
    for (const row of implementation) {
      if (row.evidence) missReasons.add(row.evidence)
    }
    if (clues.length) missReasons.add('local_clue')
    if (!missReasons.size) missReasons.add(implementation.length ? 'not_in_implementation' : 'no_implementation')
  }
  return { implementation, rank, clues, missReasons: [...missReasons] }
}

// One observation per query and temperature, including zero credit for misses.
export function summarizeRanking(runs) {
  const hits = runs.filter(row => row.rank !== null)
  const missReasons = {}
  for (const row of runs) {
    for (const reason of row.missReasons) missReasons[reason] = (missReasons[reason] ?? 0) + 1
  }
  return {
    hitAt1: runs.length ? hits.filter(row => row.rank === 1).length / runs.length : null,
    hitAt3: runs.length ? hits.length / runs.length : null,
    mrrAt3: runs.length ? hits.reduce((sum, row) => sum + 1 / row.rank, 0) / runs.length : null,
    missReasons,
  }
}
