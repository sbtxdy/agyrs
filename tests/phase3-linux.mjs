// Linux: node tests/phase3-linux.mjs [path/to/native/agyrs]
// Isolated source copy with Windows dependencies gated: node tests/phase3-linux.mjs --probe
// WSL interoperability control only: node tests/phase3-linux.mjs --windows-control target/debug/agyrs.exe
// Exit 0 = all checks passed for the named platform, 1 = mismatch, 2 = blocked.
import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { accessSync, closeSync, constants, mkdirSync, mkdtempSync, openSync, readFileSync, readSync, readdirSync, rmSync, writeFileSync } from 'node:fs'
import { release, tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { buildIsolatedEnv } from './sandbox-env.mjs'
import { NativeStdioMcpClient } from './shell-blackbox/client.mjs'
import { buildProbe } from './phase3-linux/build.mjs'

const root = fileURLToPath(new URL('../', import.meta.url))
const control = process.argv[2] === '--windows-control'
const supplied = process.argv[control ? 3 : 2]
const isolated = process.argv[2] === '--probe'
const platform = control ? 'WSL -> Windows PE control' : isolated ? 'Linux ELF (adapted test copy)' : 'Linux ELF'
const files = {
  'price.js': 'export function netPrice(value) {\n  return value - 17\n}\nexport const unrelated = 91\n',
  'cart.js': "import { netPrice } from './price.js'\nexport function quote() { return netPrice(42) }\n",
}
const probes = [
  {
    tool: 'batch_search', args: { queries: [{ type: 'text', pattern: 'netPrice(42)' }] },
    cli: ['search', 'netPrice(42)'], expected: [/cart\.js\s+2: .*netPrice\(42\)/],
  },
  {
    tool: 'quick_outline', args: { paths: ['price.js'] },
    cli: ['outline', 'price.js'], expected: [/price\.js/, /\bnetPrice\b/],
  },
  {
    tool: 'read_slices', args: { slices: [{ path: 'price.js', symbol: 'netPrice' }] },
    cli: ['read', 'price.js::netPrice'], expected: [/return value - 17/, /[a-f0-9]{12}/],
  },
  {
    tool: 'analyze', args: { action: 'symbol_refs', symbol: 'netPrice' },
    cli: ['refs', 'netPrice'], expected: [/price\.js/, /cart\.js:2/],
  },
]

function binary(temp) {
  if (isolated) return buildProbe(root, temp)
  if (supplied) return resolve(supplied)
  assert.ok(!control, 'provide the Windows control executable')
  const entry = readFileSync(join(root, 'crates/agyrs-app/src/main.rs'), 'utf8')
  if (entry.includes('compile_error!("agyrs only supports Windows.")')) {
    console.log('Source blocker: crates/agyrs-app/src/main.rs explicitly rejects non-Windows targets')
  }
  const target = join(temp, 'target')
  const build = spawnSync('cargo', ['build', '--locked', '--offline', '--keep-going',
    '-p', 'agyrs-search', '-p', 'agyrs-outline', '-p', 'agyrs-analyze', '-p', 'agyrs-mcp',
    '-p', 'agyrs-app', '--target-dir', target], { cwd: root, stdio: 'inherit' })
  if (build.error) throw build.error
  assert.equal(build.status, 0, `cargo build failed (${build.status ?? build.signal})`)
  return join(target, 'debug/agyrs')
}

function checkFormat(command) {
  accessSync(command, constants.X_OK)
  const fd = openSync(command, 'r')
  const header = Buffer.alloc(4)
  try {
    readSync(fd, header)
  } finally {
    closeSync(fd)
  }
  const magic = control ? 'MZ' : '\x7fELF'
  assert.equal(header.toString('latin1', 0, magic.length), magic, `expected ${platform}: ${command}`)
}

function validate(probe, text) {
  for (const pattern of probe.expected) assert.match(text, pattern)
  if (probe.tool === 'read_slices') assert.doesNotMatch(text, /unrelated/)
}

async function run(temp) {
  let command
  try {
    command = binary(temp)
    checkFormat(command)
  } catch (error) {
    console.error(error.message)
    for (const item of [...probes.map(probe => probe.tool), 'MCP', 'CLI']) console.error('BLOCKED', item)
    process.exitCode = 2
    return
  }
  const cwd = join(temp, 'sample project')
  mkdirSync(cwd)
  for (const [path, source] of Object.entries(files)) writeFileSync(join(cwd, path), source)
  const env = buildIsolatedEnv(join(temp, 'state'), {
    AGYRS_NO_IPC: '1', AGYRS_SESSION_IPC: '0', AGYRS_HOT_RELOAD: '0', AGYRS_LSP_DISABLE: '1',
  })
  let workspace = cwd
  if (control) {
    workspace = execFileSync('wslpath', ['-w', cwd], { encoding: 'utf8' }).trim()
    env.WSLENV = 'AGYRS_PLUGIN_DATA/p:PLUGIN_DATA/p:AGYRS_IPC_DIR/p:AGYRS_NO_IPC:AGYRS_SESSION_IPC:AGYRS_HOT_RELOAD:AGYRS_LSP_DISABLE'
  }
  const failed = new Set()
  const client = new NativeStdioMcpClient({ name: 'phase3-linux', version: '1' }, { timeoutMs: 15000 })
  let ready = false
  try {
    const connecting = client.connect({ command, args: ['mcp', '--workspace', workspace, '--profile', 'code', '--read-only'], cwd, env })
    client.proc.once('error', error => console.error(error.message))
    client.proc.stdin.on('error', error => console.error(error.message))
    await connecting
    const names = (await client.listTools()).tools.map(tool => tool.name)
    for (const { tool } of probes) assert.ok(names.includes(tool), `missing ${tool}`)
    for (const tool of ['apply_edits', 'rename_symbol', 'exec', 'exec_batch']) assert.ok(!names.includes(tool), tool)
    ready = true
    console.log('PASS MCP initialize + read-only tools/list')
  } catch (error) {
    failed.add('MCP')
    console.error('FAIL MCP', error.message)
  }
  try {
    for (const probe of probes) {
      const result = spawnSync(command, [...probe.cli, '--no-ipc', '--cwd', workspace], {
        cwd, env, encoding: 'utf8', timeout: 20000,
      })
      try {
        if (result.error) throw result.error
        assert.equal(result.status, 0, result.stderr)
        validate(probe, result.stdout)
        console.log('PASS CLI', probe.tool)
      } catch (error) {
        failed.add('CLI')
        console.error('FAIL CLI', probe.tool, error.message)
      }
      if (!ready) continue
      try {
        const result = await client.callTool({ name: probe.tool, arguments: { cwd: workspace, ...probe.args } })
        const text = result.content.map(item => item.text).join('\n')
        assert.ok(!result.isError, text)
        validate(probe, text)
        console.log('PASS MCP', probe.tool)
      } catch (error) {
        failed.add(probe.tool)
        console.error('FAIL MCP', probe.tool, error.message)
      }
    }
  } finally {
    await client.close()
  }
  assert.deepEqual(readdirSync(cwd).sort(), Object.keys(files).sort())
  for (const [path, source] of Object.entries(files)) assert.equal(readFileSync(join(cwd, path), 'utf8'), source)
  assert.equal(failed.size, 0, `failed: ${[...failed].join(', ')}`)
  console.log(`PASS ${platform} including fixture integrity`)
}

console.log(`${platform} | ${process.platform} ${release()} | ${process.version}`)
assert.equal(process.platform, 'linux', 'Run with Linux Node')
function controlTempDir() {
  const windowsTemp = execFileSync('powershell.exe', ['-NoProfile', '-Command',
    '[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false); [IO.Path]::GetTempPath()'],
  { encoding: 'utf8' }).trim()
  assert.match(windowsTemp, /^[a-z]:\\/i)
  return execFileSync('wslpath', ['-u', windowsTemp], { encoding: 'utf8' }).trim()
}
const temp = mkdtempSync(join(control ? controlTempDir() : tmpdir(), 'phase3-linux-'))
try {
  await run(temp)
} catch (error) {
  console.error(error.message)
  process.exitCode = 1
} finally {
  rmSync(temp, { recursive: true, force: true })
}
