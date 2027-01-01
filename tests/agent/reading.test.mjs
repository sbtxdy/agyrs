import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { renderToolRules } from '../../scripts/antigravity-rules.mjs'
import { digest } from './experiment-core.mjs'
import { readingTemplates, renderCodeIntelSkill } from './reading.mjs'

const read = path => readFileSync(new URL('../../' + path, import.meta.url), 'utf8')
const skill = read('skills/agyrs-code-intel/SKILL.md')
const full = read('plugin/rules/AGENTS.windows.md')
const code = read('plugin/rules/AGENTS.windows-code.md')
const codeTools = ['batch_search', 'apply_edits', 'quick_outline', 'read_slices', 'checkpoint', 'analyze',
  'rename_symbol', 'inspect', 'code_actions', 'trace', 'changes']
const allTools = [...codeTools, 'verify_delta', 'exec', 'exec_batch', 'log_read']

// Pin both rendered texts for the current 15-tool Antigravity reading variants.
// Archived replays use the original manifest and digest in each recorded plan.
const frozen = {
  batch: {
    rules: '39694304d14ba7f68ddace494d93acf8547894e824b34cb9d158cca34c5dbc81',
    skill: '787f13023d075465ce96e63ecc119da58e5db598dd2769af1b2122dca289ba85',
  },
  parallel: {
    rules: '74d4ac7cfd1e61b17e425f65ff4f0bbc1802ab152422fd475d2e6c33bd8664ea',
    skill: 'b26132ac88e170f1f6518ef99f76849a939a8e414006bbe9f164860d471340f4',
  },
  narrow: {
    rules: '999562637d18b800168f7b45e75ab1286fd987092972a2ea58a6f02f74758094',
    skill: '0afc0a4ba5d9eddee7b6245a4b4bd946e299922693c0602be2f72a86a32b3f2f',
  },
}

for (const [reading, expected] of Object.entries(frozen)) {
  test(reading + ' matches the pinned skill and rules and keeps both rule profiles within budget', () => {
    for (const [rules, tools] of [[full, allTools], [code, codeTools]]) {
      const template = readingTemplates({ reading, rules, skill })
      const rendered = renderToolRules(template.rules, tools, false)
      const guide = renderCodeIntelSkill(template.skill, 'antigravity', tools)
      if (rules === full) {
        assert.equal(digest(rendered), expected.rules)
        assert.equal(digest(guide), expected.skill)
      }
      assert.ok(Buffer.byteLength(rules) <= 3000)
      assert.ok(Buffer.byteLength(template.rules) <= 3000)
      assert.ok(Buffer.byteLength(rendered) <= 3000)
      assert.doesNotMatch(rendered, /Repo\/dir `context_lines:0`/)
      assert.match(rendered, /Keep checks, ≤30 expanded selectors, output budget/)
      assert.match(rendered, /Replay resume JSON or `cursor\.tool` \+ `cursor\.arguments` in-session/)
      assert.doesNotMatch(renderToolRules(template.rules, ['batch_search'], false), /^- `read_slices`/m)
      assert.doesNotMatch(guide, /<!-- agyrs:/)
      assert.match(guide, /Reuse definition bodies already delivered/)
      assert.match(guide, /prior results sequential and retain required checks/)
      assert.match(guide, /Never widen reads or raise budgets just to cut calls/)
      assert.match(guide, /Pass `resume request` JSON verbatim/)
      const example = JSON.parse(guide.match(/^- `(\{"cwd":"D:\/repo"[^\n]+\})`$/m)[1])
      assert.equal(new Set(example.slices.map(slice => slice.path)).size, 2)
      assert.equal(example.slices[1].radius, reading === 'narrow' ? 8 : 6)
      assert.equal(guide.includes('## `verify_delta`'), tools === allTools)
    }
  })

  test(reading + ' only adds guidance to the enabled Antigravity read_slices section', () => {
    const template = readingTemplates({ reading, rules: full, skill })
    for (const tools of [allTools, codeTools]) {
      assert.equal(renderCodeIntelSkill(template.skill, 'generic', tools), renderCodeIntelSkill(skill, 'generic', tools))
    }
    assert.equal(renderCodeIntelSkill(template.skill, 'antigravity', ['batch_search']),
      renderCodeIntelSkill(skill, 'antigravity', ['batch_search']))
    assert.match(renderCodeIntelSkill(template.skill, 'antigravity', ['read_slices']), /same `read_slices\.slices` array, across files/)
  })
}

test('a missing or ambiguous template anchor cannot silently change the experiment', () => {
  assert.throws(() => readingTemplates({ reading: 'batch', rules: full + full, skill }), /one reading template anchor/)
  assert.throws(() => readingTemplates({ reading: 'narrow', rules: code, skill: '' }), /one reading template anchor/)
})
