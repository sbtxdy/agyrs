import { invocation } from './hosts.mjs'

export function experimentInvocation(spec) {
  const { arm } = spec
  const disabled = !Object.values(arm.components).some(Boolean)
  const normal = { ...spec, group: disabled ? 'native' : 'candidate' }
  const request = invocation(normal)
  if (spec.agyBin) request.command = spec.agyBin
  if (request.pluginServer) {
    const args = request.pluginServer.args
    args[args.length - 1] = 'experiment'
  }
  return request
}
