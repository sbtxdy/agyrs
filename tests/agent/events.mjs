import { relative } from 'node:path'

// One turn per process. Codex includes cached input, Carbon reports it separately.
// Both hosts already include reasoning in output.
function usage(raw, agy) {
  if (!raw) return null
  const cached = agy ? raw.cache_read_tokens : raw.cached_input_tokens
  const reasoning = agy ? raw.thinking_tokens : raw.reasoning_output_tokens
  const { input_tokens: input, output_tokens: output } = raw
  if (![input, cached, output].every(n => Number.isSafeInteger(n) && n >= 0)) return null
  if (!agy && cached > input) return null
  if (agy && raw.total_tokens != null && raw.total_tokens !== input + output) return null
  if (reasoning != null && (!Number.isSafeInteger(reasoning) || reasoning < 0 || reasoning > output)) return null
  return { input: agy ? input + cached : input, cached, output, reasoning: reasoning ?? null }
}

function codex(events) {
  const calls = []
  const sessions = events.filter(e => e.type === 'thread.started')
  const turns = events.filter(e => e.type === 'turn.completed')
  let answer = ''
  for (const { type, item } of events) {
    if (type !== 'item.completed') continue
    if (item.type === 'agent_message') {
      if (item.phase === 'final_answer') answer = item.text
      continue
    }
    // exec is a wrapper around nested native and MCP operations.
    if (item.type === 'tool_call' && item.tool === 'exec') continue
    if (['reasoning', 'todo_list'].includes(item.type)) continue
    const failed = item.status === 'failed' || Boolean(item.error)
    if (item.type === 'mcp_tool_call') {
      calls.push({
        name: item.tool, server: item.server || 'unknown', action: item.arguments?.action,
        parameters: item.arguments,
        approvalBlocked: /requires approval, but approval policy is never/i.test(item.error?.message ?? ''),
        failed: failed || Boolean(item.result?.is_error || item.result?.isError),
        output: item.result?.structured_content?.text ?? item.result?.structuredContent?.text ??
          item.result?.content?.map(block => block.text).join('\n') ?? item.error?.message,
      })
    } else {
      calls.push({
        name: item.tool ?? item.type, output: item.aggregated_output, command: item.command, changes: item.changes,
        ...(Number.isInteger(item.exit_code) && { exit_code: item.exit_code }),
        failed: failed || (item.exit_code != null && item.exit_code !== 0),
      })
    }
  }
  return {
    session: sessions[0]?.thread_id, answer, calls, denied: null,
    completed: sessions.length === 1 && turns.length === 1,
    usage: turns.length === 1 ? usage(turns[0].usage, false) : null,
  }
}

function consistentSteps(total, responses) {
  const steps = responses.map(step => usage(step.usage, true))
  if (steps.includes(null)) return false
  for (const key of ['input', 'cached', 'output']) {
    if (steps.reduce((sum, step) => sum + step[key], 0) !== total[key]) return false
  }
  if (total.reasoning == null) return true
  // A step without a reasoning breakdown can account for up to its entire output.
  const min = steps.reduce((sum, step) => sum + (step.reasoning ?? 0), 0)
  const max = steps.reduce((sum, step) => sum + (step.reasoning ?? step.output), 0)
  return min <= total.reasoning && total.reasoning <= max
}

function antigravity(events, model, cwd, service) {
  const calls = []
  const init = events.filter(e => e.event === 'init')
  const results = events.filter(e => e.event === 'result')
  const result = results[0]?.result
  const session = init[0]?.conversation_id
  const steps = events.map(e => e.step_update).filter(step =>
    ['DONE', 'ERROR', 'FAILED', 'CANCELLED', 'CANCELED'].includes(step?.state))
  const responses = steps.filter(step => step.step_type === 'agent_response' && step.state === 'DONE')
  let measured = results.length === 1 ? usage(result?.usage, true) : null
  if (measured && responses.length && !consistentSteps(measured, responses)) measured = null
  for (const step of steps) {
    if (step.step_type !== 'tool') continue
    const { parameters = {}, output: text, error } = step.tool_info ?? {}
    const output = text ?? error?.message
    const failed = step.state !== 'DONE' || Boolean(error)
    const name = step.tool_name ?? 'unknown'
    if (name === 'call_mcp_tool') {
      calls.push({
        name: parameters.ToolName, server: parameters.ServerName || 'unknown',
        action: parameters.Arguments?.action, parameters: parameters.Arguments, failed, output,
      })
    } else if (name.startsWith('mcp_' + service + '_')) {
      calls.push({ name: name.slice(service.length + 5), direct: true, server: service, action: parameters.action, parameters, failed, output })
    } else if (name.startsWith('mcp_')) {
      calls.push({ name, server: 'unknown', failed, output })
    } else {
      calls.push({ name, parameters, failed, output, command: parameters.CommandLine,
        ...(Number.isSafeInteger(step.step_index) && { stepIndex: step.step_index }) })
    }
  }
  const identified = init.length === 1 && results.length === 1 && session === result?.conversation_id &&
    init[0].init?.model === model && typeof init[0].init.cwd === 'string' && !relative(cwd, init[0].init.cwd) &&
    steps.every(step => !step.conversation_id || step.conversation_id === session)
  return {
    directTools: calls.filter(call => call.direct).map(call => call.name),
    session, calls, answer: result?.response ?? '', denied: result?.denied_actions?.length ?? 0,
    completed: identified && result.status === 'SUCCESS',
    printTimeout: identified && result.status === 'ERROR' && result.finished_reason === 'print_timeout',
    usage: measured,
  }
}

// Normalize line numbers from read_slices, pack_context, nl and numbered shell output.
export function sourceLine(raw) {
  return raw.replace(/^\s*>?\d+(?:[:|-]|\s+\||\s+)/, '').trim()
}

// Count repeated non-empty fixture lines visible in different tool responses.
// A host may emit only file-size metadata. Never equate that with an empty read.
function duplicates(calls, task) {
  if (task.repo) return null // Replays keep repository digests only.
  const source = new Set(Object.values(task.files).flatMap(text => text.split('\n').map(line => line.trim())))
  const seen = new Set()
  let bytes = 0
  for (const call of calls) {
    if (call.failed || call.name === 'file_change' || call.name === 'edit_file') continue
    if (typeof call.output !== 'string' || call.name === 'read_file') return null
    const lines = new Set()
    for (const raw of call.output.split('\n')) {
      const line = sourceLine(raw)
      if (line && source.has(line)) lines.add(line)
    }
    for (const line of lines) {
      if (seen.has(line)) bytes += Buffer.byteLength(line)
      seen.add(line)
    }
  }
  return bytes
}

export function parseEvents(events, { host, model, cwd, task, service = 'bench' }) {
  const trace = host === 'agy' ? antigravity(events, model, cwd, service) : codex(events)
  const { calls, ...fields } = trace
  const tools = []
  const pending = new Set()
  let retries = 0
  for (const call of calls) {
    const name = call.server ? call.server + '/' + call.name : call.name
    tools.push(name)
    if (pending.delete(name)) retries++
    if (call.failed) pending.add(name)
  }
  return {
    ...fields, tools, retries, calls: calls.length, failures: calls.filter(c => c.failed).length,
    duplicateBytes: duplicates(calls, task), operations: calls,
  }
}
