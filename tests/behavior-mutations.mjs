// Build one Rust change at a time in a private source tree. Never patch the checkout.
import { execFileSync } from 'node:child_process'
import { cpSync, lstatSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

const probes = [
  {
    id: 'atomic', path: 'agyrs-edits/src/render/inline_verify.rs',
    from: '&& ctx.rollback_on_verify_fail', to: '&& !ctx.rollback_on_verify_fail',
    assertion: 'rollback restores exact bytes',
  },
  {
    id: 'filtered', path: 'agyrs-edits/src/journal/delta/selector.rs',
    from: 'arg.starts_with("--test-name-pattern=")', to: 'arg == "--test-name-pattern="',
    assertion: 'filtered run cannot prove resolution',
  },
  {
    id: 'range', path: 'agyrs-outline/src/slices/mod.rs',
    from: 'start <= window.start && window.end <= end', to: 'start == window.start && window.end == end',
    assertion: 'covered range should be deduplicated',
  },
  {
    id: 'bytes', path: 'agyrs-shell/src/output/window_read/decoders.rs',
    from: 'next_offset: probe_start + split.end as u64,',
    to: 'next_offset: probe_start + split.end.saturating_sub(1) as u64,',
    assertion: 'cursor advances by the delivered bytes',
  },
  {
    id: 'bytes', path: 'agyrs-shell/src/jobs/read_pages.rs',
    from: 'text: res.text,',
    to: 'text: { let mut text = res.text; text.pop(); text },',
    assertion: 'page must contain every byte',
  },
  {
    id: 'impact', path: 'agyrs-analyze/src/task_context/impact.rs',
    from: 'let rows = if caller.test {', to: 'let rows = if !caller.test {',
    assertion: 'production caller classification',
  },
  {
    id: 'migration', path: 'agyrs-mcp/src/cli/analyze.rs',
    from: 'use task_context with dep_graph and outline instead.', to: 'use dep_graph and outline instead.',
    assertion: 'CLI recovery points to task_context',
  },
]

export function readMutationSites(root) {
  return probes.map(probe => {
    const file = join(root, 'crates', probe.path)
    const source = readFileSync(file, 'utf8')
    if (source.split(probe.from).length !== 2) throw new Error('Expected one mutation site: ' + probe.path)
    return { ...probe, file, source }
  })
}

export async function mutate(root, execute, passed) {
  const dir = mkdtempSync(join(tmpdir(), 'agyrs-mutations-'))
  const target = join(dir, 'target')
  async function buildAndRun(ids) {
    const output = execFileSync('cargo', [
      'build', '--locked', '--target-dir', target, '-p', 'agyrs-app', '--message-format=json-render-diagnostics',
    ], {
      cwd: dir, windowsHide: true, stdio: ['ignore', 'pipe', 'inherit'], encoding: 'utf8', maxBuffer: 8 * 1024 * 1024,
    })
    const artifacts = output.trim().split(/\r?\n/).map(line => JSON.parse(line))
      .filter(event => event.reason === 'compiler-artifact' && event.target.name === 'agyrs' && event.executable)
    if (artifacts.length !== 1) throw new Error('Expected one agyrs executable from Cargo')
    return execute(artifacts[0].executable, ids)
  }
  try {
    for (const part of ['Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', '.mbx.toml', 'crates', 'skills']) {
      cpSync(join(root, part), join(dir, part), {
        recursive: true,
        filter(path) {
          if (lstatSync(path).isSymbolicLink()) throw new Error('Linked build input: ' + path)
          return true
        },
      })
    }
    const sites = readMutationSites(dir)
    const control = await buildAndRun([...new Set(probes.map(probe => probe.id))])
    if (!passed(control)) throw new Error('Mutation control failed: ' + JSON.stringify(control))
    const results = []
    for (const { id, path, from, to, assertion, file, source } of sites) {
      writeFileSync(file, source.replace(from, () => to))
      try {
        const result = await buildAndRun([id])
        const row = result.cases[id]
        const detected = !result.errors.length && result.sha256 !== control.sha256 &&
          row?.status === 'failed' && row.code === 'ERR_ASSERTION' && row.message?.startsWith(assertion)
        results.push({ id, path, assertion, detected, sha256: result.sha256, row, errors: result.errors })
      } finally {
        writeFileSync(file, source)
      }
    }
    return { control, mutations: results, ok: results.length > 0 && results.every(row => row.detected) }
  } finally {
    rmSync(dir, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 })
  }
}
