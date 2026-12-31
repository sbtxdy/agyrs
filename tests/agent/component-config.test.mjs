import assert from 'node:assert/strict'
import { join } from 'node:path'
import { test } from 'node:test'
import { buildCodexArms, componentOverrides, componentTransport } from './component-config.mjs'

const events = ['session_start', 'user_prompt_submit', 'pre_tool_use', 'post_tool_use']
const hookState = '{' + events.map((event, i) => JSON.stringify('agyrs@agyrs-local:hooks/hooks.json:' + event + ':0:0') +
  '={trusted_hash="sha256:' + String(i).repeat(64) + '",trusted_content_hash="sha256:' + 'a'.repeat(64) + '"}').join(',') + '}'
const cache = join(process.cwd(), 'fake-plugin-cache')

test('all component masks preserve each trust hash and independently switch every declared component', () => {
  assert.deepEqual(componentOverrides(0, { cache, hookState }), [])
  for (let mask = 1; mask < 16; mask++) {
    const config = componentOverrides(mask, { cache, hookState })
    const hooks = config[0]
    for (const [i, event] of events.entries()) {
      const enabled = Boolean(mask & (event === 'session_start' ? 2 : 4))
      const id = JSON.stringify('agyrs@agyrs-local:hooks/hooks.json:' + event + ':0:0')
      assert.ok(hooks.includes(id + '={trusted_hash="sha256:' + String(i).repeat(64) + '",trusted_content_hash="sha256:' + 'a'.repeat(64) + '",enabled=' + enabled + '}'))
    }
    for (const name of ['agyrs-code-intel', 'agyrs-edit-shell']) {
      assert.ok(config[1].includes('{path=' + JSON.stringify(join(cache, 'skills', name, 'SKILL.md')) + ',enabled=' + Boolean(mask & 8) + '}'))
    }
  }
})

test('component overrides reject incomplete or already altered trust state', () => {
  assert.throws(() => componentOverrides(16, { cache, hookState }))
  assert.throws(() => componentOverrides(1, { cache, hookState: hookState.replace('post_tool_use', 'other') }))
  assert.throws(() => componentOverrides(1, { cache, hookState: hookState.replace('trusted_hash=', 'enabled=false,trusted_hash=') }))
})

test('MCP switches retain the complete proxy transport and approval declarations', () => {
  const input = 'mcp_servers.agyrs={command="node",args=["proxy.mjs"],required=true,tools={exec={approval_mode="approve"}}}'
  assert.equal(componentTransport(input, false), input.slice(0, -1) + ',enabled=false}')
  assert.equal(componentTransport(input, true), input.slice(0, -1) + ',enabled=true}')
  assert.throws(() => componentTransport('mcp_servers.agyrs.enabled=false', false))
})

test('all 16 Codex masks preserve saved trust and the four component flags', () => {
  const arms = buildCodexArms(cache, ['--strict-config', '-c', 'hooks.state=' + hookState])
  assert.equal(arms.length, 16)
  assert.deepEqual(arms.map(arm => arm.id), ['native', ...Array.from({ length: 15 }, (_, i) => 'c' + String(i + 1).padStart(2, '0'))])
  for (const [mask, arm] of arms.entries()) {
    assert.equal(arm.mask, mask)
    assert.deepEqual(arm.components, { mcp: Boolean(mask & 1), sessionStart: Boolean(mask & 2), otherHooks: Boolean(mask & 4), skills: Boolean(mask & 8) })
    if (!mask) { assert.deepEqual(arm.config, []); continue }
    assert.equal(arm.config[0].replace(/,enabled=(?:true|false)/g, ''), 'hooks.state=' + hookState)
    for (const event of events) {
      const record = arm.config[0].split('hooks/hooks.json:' + event + ':0:0"={')[1].split('}')[0]
      assert.ok(record.endsWith('enabled=' + (event === 'session_start' ? arm.components.sessionStart : arm.components.otherHooks)))
    }
    assert.equal((arm.config[1].match(new RegExp('enabled=' + arm.components.skills, 'g')) ?? []).length, 2)
  }
})
