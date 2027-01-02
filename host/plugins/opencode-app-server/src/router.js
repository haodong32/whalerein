/**
 * Multi-workspace router over OpenCode v2 plugin contexts (`setup(ctx)`).
 *
 * OpenCode Desktop's background service invokes `setup(ctx)` once per opened
 * workspace directory inside the same process. This router aggregates all
 * registered workspace contexts behind one client interface:
 *
 * - `sessionList()` merges sessions across all registered workspaces and
 *   records each session's owning workspace directory;
 * - session-scoped calls (`sessionGet`, `sessionContext`, `sessionPrompt`,
 *   `sessionInterrupt`, `sessionSwitchModel`, `sessionSwitchAgent`,
 *   `permissionList`, `permissionReply`) route to the owning workspace;
 * - `sessionCreate` routes by explicit `cwd` or defaults to the most recently
 *   registered workspace;
 * - catalog calls (`modelList`, `modelDefault`, `providerList`, `agentList`)
 *   query the active default workspace.
 */

import { ERROR, rpcError } from '@whalerein/app-server-kit'

import { createClient } from './client.js'

export function createWorkspaceRouter() {
  const workspaces = new Map()
  const sessionRoutes = new Map()
  let defaultDirectory = null

  function register(directory, ctx) {
    const client = createClient(ctx, directory)
    workspaces.set(directory, { directory, ctx, client })
    defaultDirectory = directory
    return () => unregister(directory)
  }

  function unregister(directory) {
    workspaces.delete(directory)
    for (const [sid, dir] of sessionRoutes) {
      if (dir === directory) sessionRoutes.delete(sid)
    }
    if (defaultDirectory === directory) {
      const remaining = [...workspaces.keys()]
      defaultDirectory = remaining.length > 0 ? remaining[remaining.length - 1] : null
    }
  }

  function rememberSession(sessionId, directory) {
    if (typeof sessionId === 'string' && sessionId.length > 0 && workspaces.has(directory)) {
      sessionRoutes.set(sessionId, directory)
    }
  }

  function defaultWorkspace() {
    if (defaultDirectory && workspaces.has(defaultDirectory)) return workspaces.get(defaultDirectory)
    const first = workspaces.values().next().value
    if (!first) throw rpcError(ERROR.UNAVAILABLE, 'unavailable')
    return first
  }

  function workspaceForCreate(cwd) {
    if (cwd === undefined) return defaultWorkspace()
    const match = workspaces.get(cwd)
    if (!match) throw rpcError(ERROR.INVALID_PARAMS, 'invalid params')
    return match
  }

  async function workspaceForSession(sessionId) {
    const cachedDir = sessionRoutes.get(sessionId)
    if (cachedDir && workspaces.has(cachedDir)) return workspaces.get(cachedDir)
    if (workspaces.size === 0) throw rpcError(ERROR.UNAVAILABLE, 'unavailable')
    if (workspaces.size === 1) return defaultWorkspace()
    for (const entry of workspaces.values()) {
      try {
        await entry.client.sessionGet(sessionId)
        sessionRoutes.set(sessionId, entry.directory)
        return entry
      } catch (error) {
        if (error?.code === ERROR.NOT_FOUND) continue
        throw error
      }
    }
    throw rpcError(ERROR.NOT_FOUND, 'not_found')
  }

  /**
   * Aggregate workspace inventories.
   *
   * The returned `complete` flag is true only when every registered workspace
   * produced a complete native inventory. A failed or page-truncated workspace
   * still lets healthy workspaces contribute observed rows, but the union is
   * marked incomplete so callers never treat it as authoritative membership.
   */
  async function sessionListInventory() {
    const entries = [...workspaces.values()]
    if (entries.length === 0) return { items: [], complete: true }
    const results = await Promise.allSettled(
      entries.map(async entry => {
        const inventory = typeof entry.client.sessionListInventory === 'function'
          ? await entry.client.sessionListInventory()
          : { items: await entry.client.sessionList(), complete: true }
        const sessions = Array.isArray(inventory?.items) ? inventory.items : []
        return {
          directory: entry.directory,
          sessions,
          complete: inventory?.complete !== false,
        }
      }),
    )
    const seen = new Map()
    let succeeded = 0
    let complete = true
    let firstError = null
    for (const result of results) {
      if (result.status !== 'fulfilled') {
        firstError ??= result.reason
        complete = false
        continue
      }
      succeeded += 1
      const { directory, sessions, complete: workspaceComplete } = result.value
      if (!workspaceComplete) complete = false
      for (const session of Array.isArray(sessions) ? sessions : []) {
        if (!session || typeof session.id !== 'string' || session.id.length === 0) continue
        if (seen.has(session.id)) continue
        const resolvedDir = typeof session.location?.directory === 'string' && session.location.directory.length > 0
          ? session.location.directory
          : directory
        rememberSession(session.id, workspaces.has(resolvedDir) ? resolvedDir : directory)
        seen.set(session.id, {
          ...session,
          location: { ...(session.location ?? {}), directory: resolvedDir },
        })
      }
    }
    if (succeeded === 0 && firstError) throw firstError
    return { items: [...seen.values()], complete }
  }

  async function sessionList() {
    return (await sessionListInventory()).items
  }

  async function sessionCreate(body, { cwd } = {}) {
    const ws = workspaceForCreate(cwd)
    const created = await ws.client.sessionCreate(body)
    if (created?.id) rememberSession(created.id, ws.directory)
    return created
  }

  const client = {
    get directory() {
      return defaultDirectory ?? ''
    },
    hasDirectory: dir => workspaces.has(dir),
    sessionList,
    sessionListInventory,
    sessionGet: async sessionId => (await workspaceForSession(sessionId)).client.sessionGet(sessionId),
    sessionContext: async sessionId => (await workspaceForSession(sessionId)).client.sessionContext(sessionId),
    sessionCreate,
    sessionPrompt: async (sessionId, body) => (await workspaceForSession(sessionId)).client.sessionPrompt(sessionId, body),
    sessionInterrupt: async sessionId => (await workspaceForSession(sessionId)).client.sessionInterrupt(sessionId),
    sessionSwitchModel: async (sessionId, model) => (await workspaceForSession(sessionId)).client.sessionSwitchModel(sessionId, model),
    sessionSwitchAgent: async (sessionId, agent) => (await workspaceForSession(sessionId)).client.sessionSwitchAgent(sessionId, agent),
    permissionList: async sessionId => (await workspaceForSession(sessionId)).client.permissionList(sessionId),
    permissionReply: async (sessionId, requestId, decision) => (await workspaceForSession(sessionId)).client.permissionReply(sessionId, requestId, decision),
    formList: async sessionId => (await workspaceForSession(sessionId)).client.formList(sessionId),
    formReply: async (sessionId, formId, answer) => (await workspaceForSession(sessionId)).client.formReply(sessionId, formId, answer),
    formCancel: async (sessionId, formId, message) => (await workspaceForSession(sessionId)).client.formCancel(sessionId, formId, message),
    modelList: () => defaultWorkspace().client.modelList(),
    modelDefault: () => defaultWorkspace().client.modelDefault(),
    providerList: () => defaultWorkspace().client.providerList(),
    agentList: () => defaultWorkspace().client.agentList(),
    agentListFor: cwd => workspaceForCreate(cwd).client.agentList(),
    commandList: () => defaultWorkspace().client.commandList(),
    commandListForSession: async sessionId => (await workspaceForSession(sessionId)).client.commandList(),
    skillList: () => defaultWorkspace().client.skillList(),
    skillListForSession: async sessionId => (await workspaceForSession(sessionId)).client.skillList(),
  }

  return {
    register,
    unregister,
    rememberSession,
    size: () => workspaces.size,
    directories: () => [...workspaces.keys()],
    client,
  }
}
