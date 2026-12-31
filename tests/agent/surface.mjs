import { readFileSync } from 'node:fs'
import { loadToolManifest } from '../../scripts/hygiene/manifest.mjs'

export const groups = ['native', 'full', 'exec', 'search', 'core']

export const repoGroups = ['native', 'full', 'exec', 'trio', 'analysis', 'core']
export const pluginGroups = ['native', 'previous', 'candidate']

export function surfaces(exe, selected = groups) {
  const m = loadToolManifest(exe)
  function build(full, eager, previous) {
    const trio = ['batch_search', 'apply_edits', 'read_slices']
    const arms = { native: [], full, previous: full, candidate: full, exec: ['exec'], search: ['exec', 'batch_search'],
      trio, analysis: [...trio, 'analyze'], core: ['exec', ...trio] }
    return Object.fromEntries(selected.map(key => {
      const names = arms[key]
      if (names.some(name => !full.includes(name))) throw new Error('Missing surface tool')
      const preload = key === 'previous' ? previous : eager
      if (key === 'previous' && preload.some(name => !full.includes(name))) throw new Error('Missing previous tool')
      return [key, { names, eager: preload.filter(name => names.includes(name)) }]
    }))
  }
  return {
    agy: build(m.profiles.all, m.defaultEager, ['batch_search', 'apply_edits', 'quick_outline', 'read_slices', 'exec']),
  }
}

export function surfaceServer(exe, cwd, names) {
  const template = JSON.parse(readFileSync(new URL('../../plugin/mcp_config.template.json', import.meta.url)))
  return {
    command: exe, args: ['mcp', '--workspace', cwd, '--tools', names.join(',')],
    env: { ...template.mcpServers.agyrs.env, AGYRS_SHELL_SCRUB_ENV: '1' },
  }
}
