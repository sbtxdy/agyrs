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

// SHA-256 of the 15-tool Antigravity exports in frozen-v2, frozen-v3 and frozen-v4 respectively.
const frozen = {
  batch: {
    rules: 'b469b7c96fed042ba235dcad5e86fc40472c6e231cb5405057257dbc1207804f',
    skill: 'a5caa4888245fe181f7af884ee9a31caf39b4f640bdf0c8ab4ea32e3b0d33bed',
  },
  parallel: {
    rules: 'a758dd288e245e10c006fa0135f4d07c97807e084ef06e99df278129c0a7fbf8',
    skill: 'f7647ae1e75a2a73b3ce463d43b55020eda908cac07cf8b8572fddf250551db6',
  },
  narrow: {
    rules: 'ea8f79d7903f25d50e687a9a33e58fdeed089296a477b09bb7ce484aec88c135',
    skill: '2f8268092a2cdf4a5b6f3eec5f501e4c1247dbceab4a76201ce9e05e53dd6f15',
  },
}

for (const [reading, expected] of Object.entries(frozen)) {
  test(reading + ' reproduces the frozen full package and keeps both rule profiles within budget', () => {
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
