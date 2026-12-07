import { AsyncLocalStorage } from 'node:async_hooks'

const WORKSPACE_ATTACH_FAILED = 'session/workspace-attach-failed'

export function observeLifecycle(ctx) {
  const active = new AsyncLocalStorage()
  let dispose

  async function run(workspace, call, recovered) {
    if (!workspace || typeof ctx.on !== 'function') return call()
    dispose ??= ctx.on('agent/created', ({ agent }) => {
      active.getStore()?.add(agent)
    }, { global: true })
    const created = new Set()
    try {
      return await active.run(created, call)
    } catch (error) {
      // A nested error can carry the same code and name an unrelated Session.
      // Correlate it with an Agent created during this exact invocation and
      // still registered after the attachment attempt.
      const proof = error?.details
      const [agent] = created
      if (error?.code !== WORKSPACE_ATTACH_FAILED || created.size !== 1 ||
          !agent || typeof proof?.sessionId !== 'string' || proof.sessionId !== agent.session.id ||
          proof.workspaceId !== workspace.id || workspace.sessionIds.includes(proof.sessionId) ||
          ctx.get?.('agents')?.get(proof.sessionId) !== agent) {
        throw error
      }
      return { ...recovered(proof.sessionId), warning_code: 'workspace_attach_failed' }
    }
  }

  return { run, close: () => dispose?.() }
}
