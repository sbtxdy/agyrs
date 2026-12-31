import { createHash } from 'node:crypto'
import { lstatSync, readFileSync, realpathSync } from 'node:fs'
import { join, relative } from 'node:path'
import { pathToFileURL } from 'node:url'

// A native read_file result contains only counts. Bind the exact full log to
// the emitting command, the current conversation and the subsequent line read.
function retainedFile(root, session, step, output) {
  if (!/^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i.test(session) ||
      !Number.isSafeInteger(step) || step < 0 || typeof output !== 'string') return
  const path = join(root, '.gemini/antigravity-cli/brain', session, '.system_generated/steps', String(step), 'output.txt')
  const notice = "The tool's output was truncated due to being too long. You can find the full output in a file at "
  return output.startsWith(notice + pathToFileURL(path).href + '.') ? path : undefined
}

export function collectNativeLogs(events, profile) {
  const session = events.find(e => e.event === 'init')?.conversation_id
  const receipts = []
  for (const { step_update: step } of events) {
    if (step?.tool_name !== 'run_command' || step.state !== 'DONE' || step.conversation_id !== session) continue
    const path = retainedFile(profile, session, step.step_index, step.tool_info?.output)
    if (!path) continue
    const stat = lstatSync(path, { throwIfNoEntry: false })
    if (!stat) continue
    if (!stat.isFile() || stat.isSymbolicLink() || stat.size > 4 * 1024 * 1024 || relative(path, realpathSync.native(path))) {
      throw new Error('Unexpected native command log identity')
    }
    const bytes = readFileSync(path)
    receipts.push({ session, step: step.step_index, length: bytes.length,
      sha256: createHash('sha256').update(bytes).digest('hex') })
  }
  return receipts
}

export function verifyNativeLogs(operations, session, profile, receipts = [], expectedHash) {
  const reads = new Map()
  for (const [index, op] of operations.entries()) {
    if (op.name !== 'run_command' || op.failed || op.server) continue
    const path = retainedFile(profile, session, op.stepIndex, op.output)
    if (!path) continue
    const matching = receipts.filter(r => r.session === session && r.step === op.stepIndex)
    if (matching.length !== 1 || matching[0].sha256 !== expectedHash || !/^[0-9a-f]{64}$/.test(expectedHash)) continue
    for (const read of operations.slice(index + 1)) {
      if (read.name !== 'read_file' || read.failed || read.server || read.parameters?.Path !== path ||
          !(read.stepIndex > op.stepIndex) || read.output !== '16005 lines, ' + matching[0].length + ' bytes') continue
      reads.set(read, path)
      // Fixed fixture error on stdout line 7920, plus three wrapper lines.
      const { StartLine = 1, EndLine = 16005, ByteOffset = 0 } = read.parameters
      if ([StartLine, EndLine].every(Number.isSafeInteger) && StartLine > 0 && StartLine <= 7923 &&
          EndLine >= 7923 && ByteOffset === 0) op.verifiedRetainedLog = true
    }
  }
  return reads
}
