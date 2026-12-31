// Only the experiment runner applies these deltas to the normal plugin templates.
const variants = {
  batch: {
    rule: '- `read_slices` must batch all known independent cross-file gaps in one `slices` array per `cwd`. Reuse delivered definition bodies. Group `symbols` per file, use narrow ranges. Keep checks, ≤30 expanded selectors, output budget. Do not enlarge reads or budgets to cut calls. Sequence dependent reads. Replay resume JSON or `cursor.tool` + `cursor.arguments` in-session. Top-level `dedup:true` skips fully seen ranges per `rev` unless `expected_rev`. `since_rev` alone diffs one path.',
    focus: 'Split for limits or dependencies.',
  },
  parallel: {
    rule: '- `read_slices` batches narrow cross-file gaps in one `slices` array per `cwd`. Reuse definition bodies. Group `symbols` by file. Keep checks, ≤30 expanded selectors, output budget. Never widen reads or raise budgets to cut calls. Send independent batches and searches in the same turn. Sequence dependent reads. Replay resume JSON or `cursor.tool` + `cursor.arguments` in-session. `dedup:true` skips fully seen ranges per `rev` unless `expected_rev`. `since_rev` alone diffs one path.',
    focus: 'Prefer a hit line with a small radius.',
  },
  narrow: {
    rule: '- `read_slices` batch search hits across files per `cwd`. Reuse definition bodies. Start with `line` + `radius:8` per hit in one `slices` array. Group `symbols` per file. Expand only missing context. Keep checks, ≤30 expanded selectors, output budget. Send independent reads and searches in one turn. Replay resume JSON or `cursor.tool` + `cursor.arguments` in-session. Top-level `dedup:true` skips fully seen ranges per `rev` unless `expected_rev`. `since_rev` alone diffs one path.',
    focus: 'Start with `line` and `radius:8` at relevant hits. Expand only missing context, such as a branch ending outside the preview.',
  },
}

export function validateReading(reading) {
  if (typeof reading !== 'string' || !Object.hasOwn(variants, reading)) {
    throw new Error('Expected --reading batch|parallel|narrow')
  }
}

function replaceOnce(text, pattern, replacement) {
  if ([...text.matchAll(pattern)].length !== 1) throw new Error('Expected one reading template anchor ' + pattern)
  return text.replace(pattern, replacement)
}

export function readingTemplates({ reading, rules, skill }) {
  validateReading(reading)
  const { rule, focus } = variants[reading]
  rules = replaceOnce(rules, /^- `batch_search` [^\r\n]*/gm,
    '- `batch_search` groups `queries[]`. Repo/dir `context_lines:0`, production `exclude_tests:true`. Check aliases. Bodies `definition_body:true` + `enclosing_role:"def"`. Rename with tests + `enclosing:true`, omit `definition_body`, check `[scope L…]`. Reuse bodies, `rev`, `[ref in …]` and `[same impl L…]`. Glob/AST `summary`/`count`. No `output_mode` for fuzzy/symbol/read-only Git.')
  rules = replaceOnce(rules, /^- `quick_outline` [^\r\n]*/gm, '- `quick_outline` only for gaps.')
  rules = replaceOnce(rules, /^- `read_slices` [^\r\n]*/gm, rule)
  const guidance = [
    reading === 'batch'
      ? '- Put all known, independent gaps for this `cwd` in the same `read_slices.slices` array, across files. Separate calls in one turn do not batch reads.'
      : '- Put all known, independent gaps that fit for this `cwd` in the same `read_slices.slices` array, across files. Issue independent batches and searches together in one turn, including batches split for size.',
    '- Reuse definition bodies already delivered by `batch_search` or `inspect`. Read only missing or changed ranges. Keep reads that depend on prior results sequential and retain required checks.',
    '- Keep at most 30 selectors after expansion, the output budget and narrow ranges. ' + focus +
      ' Never widen reads or raise budgets just to cut calls.',
    '- `{"cwd":"D:/repo","slices":[{"path":"src/a.rs","symbols":["parse","emit"]},{"path":"tests/a.rs","line":40,"radius":' + (reading === 'narrow' ? 8 : 6) + '}]}`',
  ]
  skill = replaceOnce(skill, /^<!-- agyrs:host=antigravity -->(\r?\n)(?=- Pass `resume request`)/gm,
    (marker, newline) => marker + guidance.join(newline) + newline)
  return { rules, skill }
}

// Source-only rendering for the code-intel template, matching guides.rs.
export function renderCodeIntelSkill(markdown, host, toolNames) {
  const source = /^---\r?\nname: ([^\r\n]+)\r?\ndescription: [^\r\n]*\r?\n---\r?\n([\s\S]*)$/.exec(markdown)
  if (!source) throw new Error('Expected code-intel skill frontmatter')
  const enabled = new Set(toolNames)
  const tools = []
  let block, include = true, body = ''
  for (const line of source[2].match(/[^\n]*\n|[^\n]+$/g) ?? []) {
    const directive = line.trim()
    if (directive.startsWith('<!-- agyrs:')) {
      const opening = /^<!-- agyrs:host=(antigravity|generic) -->$/.exec(directive)
      if (opening && !block) block = opening[1]
      else if (directive === '<!-- agyrs:end -->' && block) block = undefined
      else throw new Error('Unknown, nested or unmatched agyrs directive')
      continue
    }
    const heading = /^## (.*)$/.exec(line.trimEnd())?.[1]
    if (heading !== undefined) {
      if (block) throw new Error('Host blocks must stay inside one section')
      const tool = /^`([^`]+)`/.exec(heading)?.[1]
      if (heading === 'SessionStart snapshot first') include = true
      else if (heading === 'Read-only CLI fallbacks') {
        include = ['batch_search', 'quick_outline', 'read_slices', 'trace', 'changes', 'inspect', 'analyze'].every(name => enabled.has(name))
      } else {
        include = enabled.has(tool)
        if (include) tools.push(tool)
      }
    }
    if (include && (!block || block === host)) body += line
  }
  if (block) throw new Error('Unclosed agyrs host block')
  const description = tools.length ? 'Usage and safety for ' + tools.join(', ') + '.' : 'Read the SessionStart workspace snapshot.'
  return '---\nname: ' + source[1] + '\ndescription: ' + description + '\n---\n\n' + body.trim() + '\n'
}
