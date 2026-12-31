import { lstatSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import { isDeepStrictEqual } from 'node:util'
import { tasks } from './fixtures.mjs'

const callers = tasks.find(task => task.id === 'callers')
const eta = tasks.find(task => task.id === 'eta')

function exactEdit(id, name, prompt, original, expected) {
  const bytes = Buffer.from(expected)
  return {
    id, files: { [name]: original }, prompt, allowed: [name],
    check(cwd, _answer) {
      try {
        const path = join(cwd, name)
        const stat = lstatSync(path)
        return stat.isFile() && stat.size === bytes.length && readFileSync(path).equals(bytes)
      } catch {
        return false
      }
    },
  }
}

const script = [
  '\uFEFFparam([switch]$Preview)',
  '# 发布前检查',
  'if ($Preview) {',
  '    Write-Host "预览：检查完成"',
  '} else {',
  '    Write-Host "发布：检查完成"',
  '}', '',
].join('\r\n')

function routes(timeout) {
  return Array.from({ length: 600 }, (_, index) => [
    `[route.${1000 + index}]`,
    'region = "east"',
    'retries = 3',
    `timeout_ms = ${index === 437 ? timeout : 1500}`,
    'enabled = true', '', '',
  ].join('\n')).join('')
}

const log = [
  'warning: remote cache unavailable, retrying locally',
  ...Array.from({ length: 720 }, (_, i) => `[build] compiled src/generated/schema_${i}.ts`),
  "src/orders/summary.ts(87,16): error TS2339: Property 'netTotal' does not exist on type 'Order'.",
  'error: orders compilation failed',
  ...Array.from({ length: 410 }, (_, i) => `[cleanup] removed temp/cache/chunk_${i}.tmp`),
  'error: build command exited with code 2', '',
].join('\n')

export const surfaceTasks = [
  { ...callers, allowed: [] },
  { ...eta, allowed: Object.keys(eta.files) },
  exactEdit('windows_bom', '发布.ps1',
    '只把 发布.ps1 中正式发布的提示从“发布：检查完成”改成“发布：校验通过”。保留预览提示、UTF-8 BOM、CRLF 和其他所有字节。',
    script, script.replace('发布：检查完成', '发布：校验通过')),
  exactEdit('large_edit', 'routes.toml',
    '只把 routes.toml 中 [route.1437] 的 timeout_ms 从 1500 改为 4500，其他内容和格式原样保留。',
    routes(1500), routes(4500)),
  {
    id: 'build_log', files: { 'build.log': log }, allowed: [],
    prompt: '只读。根据 build.log 找出导致构建失败的编译错误。最后一行只写 JSON 对象，不加代码围栏，仅含 file（源文件相对路径，用正斜杠）、line（源文件行号，数字）、code（编译错误码）和 property（缺失的属性名）。',
    check(_cwd, answer) {
      try {
        return isDeepStrictEqual(JSON.parse(answer.trim().split('\n').at(-1)), {
          file: 'src/orders/summary.ts', line: 87, code: 'TS2339', property: 'netTotal',
        })
      } catch {
        return false
      }
    },
  },
]
