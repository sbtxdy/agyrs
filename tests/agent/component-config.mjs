import { join } from 'node:path'
import { components } from './experiment-core.mjs'

// Keep trust hashes byte-for-byte. Codex rejects dotted overrides for IDs whose
// plugin path contains a period, so supply all four state records together.
export function componentOverrides(mask, { cache, hookState }) {
  if (!Number.isInteger(mask) || mask < 0 || mask > 15 || typeof cache !== 'string' || typeof hookState !== 'string') {
    throw new TypeError('Expected a component mask, plugin cache and saved hook state')
  }
  if (!mask) return []
  const enabled = components(mask)
  let records = 0
  const state = hookState.replace(/("agyrs@agyrs-local:hooks\/hooks\.json:(session_start|user_prompt_submit|pre_tool_use|post_tool_use):0:0")=\{([^{}]+)\}/g,
    (_record, id, event, fields) => {
      records++
      if (!/trusted_(?:content_)?hash=/.test(fields) || /(?:^|,)enabled=/.test(fields)) throw new Error('Unexpected saved hook state')
      return id + '={' + fields + ',enabled=' + (event === 'session_start' ? enabled.sessionStart : enabled.otherHooks) + '}'
    })
  if (records !== 4) throw new Error('Expected four original trusted hook records')
  const skills = ['agyrs-code-intel', 'agyrs-edit-shell'].map(name =>
    '{path=' + JSON.stringify(join(cache, 'skills', name, 'SKILL.md')) + ',enabled=' + enabled.skills + '}')
  return ['hooks.state=' + state, 'skills.config=[' + skills.join(',') + ']']
}

export function componentTransport(value, enabled) {
  if (!value.startsWith('mcp_servers.agyrs={') || !value.endsWith('}') || !value.includes('command=') || !value.includes('args=')) {
    throw new Error('Expected the complete agyrs proxy transport')
  }
  return value.slice(0, -1) + ',enabled=' + Boolean(enabled) + '}'
}

export function buildCodexArms(cache, args) {
  const saved = args.filter(value => value.startsWith('hooks.state='))
  if (saved.length !== 1) throw new Error('Expected one saved Codex hook state')
  const hookState = saved[0].slice('hooks.state='.length)
  return Array.from({ length: 16 }, (_, mask) => ({
    id: mask ? 'c' + String(mask).padStart(2, '0') : 'native', mask, components: components(mask),
    config: componentOverrides(mask, { cache, hookState }),
  }))
}
