import { parseArgs } from 'node:util'

// Only handle command-line mistakes here. Keep unexpected runner failures visible.
export function parseStudyArgs(usage, options) {
  let parsed
  try {
    parsed = parseArgs({ allowPositionals: true, options: { ...options, help: { type: 'boolean', short: 'h' } } })
  } catch (error) {
    if (!error.code?.startsWith('ERR_PARSE_ARGS_')) throw error
    console.error(error.message + '\n' + usage)
    process.exit(1)
  }
  if (parsed.values.help) {
    console.log(usage)
    process.exit(0)
  }
  return parsed
}
