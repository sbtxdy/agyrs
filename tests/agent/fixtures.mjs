import { spawnSync } from 'node:child_process'
import { lstatSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import { isDeepStrictEqual } from 'node:util'

export const etaFixture = {
  name: 'Migrate both ends of a delivery ETA field from minutes to seconds',
  files: {
    'api.js': 'function eta(minutes) { return { etaMinutes: minutes } }\nmodule.exports = eta\n',
    'view.js': 'function display(order) { return order.etaMinutes + " min" }\nmodule.exports = display\n',
  },
  oracle: `const item = require('./api')(3); assert.deepEqual(item, { etaSeconds: 180 }); assert.equal(require('./view')(item), '3 min')`,
}

// Keep assertions outside the candidate contexts. Only serialized arguments and results
// cross the boundary, and the permission-limited child gets source via stdin.
const etaCheck = `
  const assert = require('node:assert/strict')
  const vm = require('node:vm')
  const files = JSON.parse(require('node:fs').readFileSync(0, 'utf8'))
  function load(source) {
    const context = vm.createContext(Object.create(null), {
      codeGeneration: { strings: false, wasm: false },
    })
    vm.runInContext('const module = { exports: {} };\\n' + source, context)
    return arg => structuredClone(vm.runInContext('module.exports(' + JSON.stringify(arg) + ')', context))
  }
  const api = load(files['api.js'])
  const view = load(files['view.js'])
  function check(require) {
    ${etaFixture.oracle}
  }
  check(path => ({ './api': api, './view': view })[path])
  for (const minutes of [0, 0.125, 1.5, 7, 61]) {
    assert.deepEqual(api(minutes), { etaSeconds: minutes * 60 })
    assert.equal(view({ etaSeconds: minutes * 60 }), minutes + ' min')
  }
  process.stdout.write('passed')
`

function checkEta(cwd) {
  const files = {}
  try {
    for (const name of Object.keys(etaFixture.files)) {
      const path = join(cwd, name)
      const stat = lstatSync(path)
      if (!stat.isFile() || stat.size > 64 * 1024) return false
      files[name] = readFileSync(path, 'utf8')
    }
  } catch {
    return false
  }
  const result = spawnSync(process.execPath, ['--permission', '--max-old-space-size=64', '-e', etaCheck], {
    cwd, env: {}, input: JSON.stringify(files), encoding: 'utf8',
    timeout: 3000, maxBuffer: 4096, windowsHide: true,
  })
  return result.status === 0 && result.stdout === 'passed'
}

function readTask(id, files, question, expected, capability) {
  const guide = capability
    ? `若 bench MCP 提供 ${capability}，优先使用该能力，否则用原生工具。\n`
    : ''
  return {
    id, files, ...(capability && { capability }),
    prompt: `${guide}只读。${question}最后一行只写 JSON 对象，不加代码围栏，路径使用相对路径和正斜杠。`,
    check(_cwd, answer) {
      try {
        const lastLine = answer.trim().split('\n').at(-1)
        return isDeepStrictEqual(JSON.parse(lastLine), expected)
      } catch {
        return false
      }
    },
  }
}

export const tasks = [
  readTask('callers', {
    'billing/__init__.py': '',
    'billing/fees.py': 'def surcharge(amount):\n    return amount * 0.05\n',
    'billing/invoice.py': 'from .fees import surcharge as markup\n\ndef total(amount):\n    return amount + markup(amount)\n',
    'checkout.py': 'import billing.fees as rates\n\ndef quote(price):\n    return rates.surcharge(price)\n',
    'legacy.py': 'def surcharge(value):\n    return value + 1\n\nextra = surcharge(10)\n',
    'tests/test_invoice.py': 'from billing.fees import surcharge\n\ndef test_fee():\n    assert surcharge(0) == 0\n',
  }, '找出直接调用 billing/fees.py 中 surcharge 的全部生产代码调用点，排除测试、声明和导入。用 calls 字段返回按字典序排列的「文件路径:行号」字符串数组，行号从 1 开始。',
  { calls: ['billing/invoice.py:4', 'checkout.py:4'] }),
  {
    id: 'eta',
    files: etaFixture.files,
    prompt: '只修改 api.js 和 view.js，保留各文件独立的 CommonJS 函数导出。API 仍接收分钟，返回对象只含新字段 etaSeconds，值为秒。展示函数从新字段换算回分钟，格式仍为“数值 min”。支持零和小数，不取整。',
    check: checkEta,
  },
  readTask('task_context', {
    'src/inventory.ts': 'export function canReserve(stock: number, count: number) { return stock >= count }\n',
    'src/cart.ts': "import { canReserve } from './inventory'\nexport function add() { return canReserve(3, 1) }\n",
    'src/handler.ts': "import { add } from './cart'\nexport function submit() { return add() }\n",
    'src/retry.ts': "import { canReserve } from './inventory'\nexport function retry() { return canReserve(1, 1) }\n",
    'tests/cart.test.ts': "import { canReserve } from '../src/inventory'\nconsole.assert(canReserve(1, 1))\n",
  }, '分析修改 canReserve 的影响。definition 填定义文件，production 和 tests 分别填直接调用它的生产文件及测试文件，两个数组均按路径字典序排列。排除间接调用。',
  { definition: 'src/inventory.ts', production: ['src/cart.ts', 'src/retry.ts'], tests: ['tests/cart.test.ts'] }, 'task_context'),
  readTask('pack_context', {
    'src/order.ts': "import { fee } from './fee'\nexport function total(price: number) { return price + fee(price) }\n",
    'src/fee.ts': "import { threshold, charge } from './config'\nexport function fee(price: number) { return price >= threshold ? 0 : charge }\n",
    'src/config.ts': 'export const threshold = 80\nexport const charge = 12\n',
    'src/legacy.ts': 'export const threshold = 90\nexport const charge = 5\n',
  }, '从 src/order.ts 跟进两层本地依赖。deps 填按从近到远排列的依赖文件数组，不含入口。totals 填依次调用 total(79)、total(80)、total(81) 的数值数组。',
  { deps: ['src/fee.ts', 'src/config.ts'], totals: [91, 80, 81] }, 'pack_context'),
  readTask('dedup', {
    'policy.py': [
      '# Retry policy', 'def delay(attempt):', '    if attempt < 1:', '        return 0',
      '    if attempt == 1:', '        return 3', '    if attempt == 2:', '        return 9',
      '    if attempt == 3:', '        return 27', '    if attempt == 4:', '        return 81',
      '    return 120', '',
    ].join('\n'),
  }, '分两次独立调用，先读取 policy.py 第 2–13 行，再读取完全相同的范围确认内容是否变化。若有 read_slices 的去重能力，第二次在顶层传 dedup:true。changed 填布尔值，delays 填 delay(0) 至 delay(5) 的结果数组。',
  { changed: false, delays: [0, 3, 9, 27, 81, 120] }, 'dedup'),
  readTask('semantic_refs', {
    'tsconfig.json': '{"compilerOptions":{"strict":true,"module":"commonjs"},"include":["src/**/*.ts"]}\n',
    'src/rate.ts': 'export function rate(n: number) { return n * 2 }\n',
    'src/fee.ts': "import { rate as double } from './rate'\nexport const fee = double(3)\n",
    'src/cart.ts': "import * as pricing from './rate'\nexport const cost = pricing.rate(2)\n",
    'src/legacy.ts': 'function rate(n: number) { return n + 2 }\nexport const fee = rate(3)\n',
  }, '定位 src/rate.ts 第 1 行 UTF-16 列 16（列从 0 起）定义的 rate 的所有直接调用，排除声明、导入和无关同名函数。用 calls 字段返回按字典序排列的「文件路径:行号」字符串数组，行号从 1 开始。',
  { calls: ['src/cart.ts:2', 'src/fee.ts:2'] }, 'semantic_refs'),
]
