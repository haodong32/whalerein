/**
 * Thin adapter over the OpenCode v2 plugin context (`setup(ctx)`).
 *
 * Wraps the native in-process v2 context methods (`ctx.session.*`,
 * `ctx.permission.*`, `ctx.model.*`, `ctx.provider.*`, `ctx.agent.*`,
 * `ctx.event.subscribe`) and maps native failures onto the protocol's fixed
 * error table. Product code never touches raw context errors directly.
 */

import { ERROR, rpcError } from '@whalerein/app-server-kit'

// Hard safety bound for a single native `session.list` crawl. Ordinary
// inventories may legitimately span more than a handful of pages; hitting the
// bound is reported as an incomplete inventory instead of silently claiming
// that the collected rows are the whole workspace.
const MAX_SESSION_PAGES = 200

const STATUS_MESSAGES = Object.freeze({
  [ERROR.NOT_FOUND]: 'not_found',
  [ERROR.INVALID_PARAMS]: 'invalid_params',
  [ERROR.UNAUTHORIZED]: 'unauthorized',
  [ERROR.GUARD_MISMATCH]: 'guard_mismatch',
  [ERROR.UNAVAILABLE]: 'unavailable',
})

function statusOf(error) {
  if (!error || typeof error !== 'object') return undefined
  const candidates = [
    error.status,
    error.statusCode,
    error.response?.status,
    error.cause?.status,
    error.data?.status,
    error.body?.status,
  ]
  for (const candidate of candidates) {
    if (Number.isSafeInteger(candidate) && candidate >= 100 && candidate <= 599) return candidate
  }
  return undefined
}

/**
 * Map a native OpenCode v2 failure onto the protocol error table. An already
 * classified `RpcError` passes through unchanged.
 */
export function classifyError(error, overrides = {}, fallbackStatus) {
  if (error && error.name === 'RpcError' && Number.isInteger(error.code) && error.code < 0) return error
  const status = statusOf(error) ?? (Number.isSafeInteger(fallbackStatus) ? fallbackStatus : undefined)
  const override = status === undefined ? undefined : overrides[status]
  if (override !== undefined) return rpcError(override, STATUS_MESSAGES[override] ?? 'unavailable')
  if (status === 404) return rpcError(ERROR.NOT_FOUND, 'not_found')
  if (status === 400 || status === 422) return rpcError(ERROR.INVALID_PARAMS, 'invalid_params')
  if (status === 401 || status === 403) return rpcError(ERROR.UNAUTHORIZED, 'unauthorized')
  const message = typeof error?.message === 'string' ? error.message : ''
  if (/not found/i.test(message)) return rpcError(ERROR.NOT_FOUND, 'not_found')
  if (/SchemaError|InvalidRequest|Missing key|Expected /i.test(message)) {
    return rpcError(ERROR.INVALID_PARAMS, 'invalid_params')
  }
  return rpcError(ERROR.UNAVAILABLE, 'unavailable')
}

function unwrapData(payload) {
  if (Array.isArray(payload)) return payload
  if (payload && typeof payload === 'object' && Array.isArray(payload.data)) return payload.data
  return []
}

function unwrapListStrict(payload) {
  if (Array.isArray(payload)) return payload
  if (payload && typeof payload === 'object' && Array.isArray(payload.data)) return payload.data
  return null
}

function unwrapObject(payload) {
  if (payload && typeof payload === 'object' && Object.hasOwn(payload, 'data') && payload.data && typeof payload.data === 'object') {
    return payload.data
  }
  return payload
}

/**
 * Wrap the native OpenCode v2 plugin context.
 */
export function createClient(ctx, directory) {
  if (!ctx || typeof ctx !== 'object') throw new TypeError('OpenCode app server requires an OpenCode v2 plugin context')

  async function call(run, overrides) {
    try {
      return await run()
    } catch (error) {
      if (error instanceof TypeError) throw error
      throw classifyError(error, overrides)
    }
  }

  function requireMethod(value, name) {
    if (typeof value !== 'function') throw new TypeError(`OpenCode app server requires the OpenCode ${name} API`)
    return value
  }

  /**
   * Crawl native `session.list` pages.
   *
   * Returns `{ items, complete }`; `complete` is false only when the safety
   * page bound stopped the crawl while native pages still remained.
   */
  async function sessionListInventory() {
    const fn = requireMethod(ctx.session?.list, 'session.list')
    const items = []
    let cursor
    for (let page = 0; page < MAX_SESSION_PAGES; page += 1) {
      const payload = await call(() => fn.call(ctx.session, cursor ? { cursor } : undefined))
      if (Array.isArray(payload)) return { items: [...items, ...payload], complete: true }
      const data = Array.isArray(payload?.data) ? payload.data : []
      items.push(...data)
      const next = typeof payload?.cursor?.next === 'string' && payload.cursor.next.length > 0
        ? payload.cursor.next
        : undefined
      if (!next) return { items, complete: true }
      // A repeated cursor cannot be advanced, so the crawl stopped before the
      // native inventory was exhausted.
      if (next === cursor) return { items, complete: false }
      cursor = next
    }
    return { items, complete: false }
  }

  async function sessionList() {
    return (await sessionListInventory()).items
  }

  return {
    directory,
    sessionList,
    sessionListInventory,
    sessionGet: sessionId => call(async () => unwrapObject(
      await requireMethod(ctx.session?.get, 'session.get').call(ctx.session, { sessionID: sessionId }),
    )),
    sessionContext: sessionId => call(async () => unwrapData(
      await requireMethod(ctx.session?.context, 'session.context').call(ctx.session, { sessionID: sessionId }),
    )),
    sessionCreate: body => call(async () => unwrapObject(
      await requireMethod(ctx.session?.create, 'session.create').call(ctx.session, body ?? {}),
    )),
    sessionPrompt: (sessionId, body) => call(async () => unwrapObject(
      await requireMethod(ctx.session?.prompt, 'session.prompt').call(ctx.session, { sessionID: sessionId, ...body }),
    )),
    sessionInterrupt: sessionId => call(() => requireMethod(ctx.session?.interrupt, 'session.interrupt')
      .call(ctx.session, { sessionID: sessionId })),
    sessionSwitchModel: (sessionId, model) => call(() => requireMethod(ctx.session?.switchModel, 'session.switchModel')
      .call(ctx.session, { sessionID: sessionId, model })),
    sessionSwitchAgent: (sessionId, agent) => call(() => requireMethod(ctx.session?.switchAgent, 'session.switchAgent')
      .call(ctx.session, { sessionID: sessionId, agent })),
    permissionList: sessionId => call(async () => {
      const payload = await requireMethod(ctx.permission?.list, 'permission.list').call(ctx.permission, { sessionID: sessionId })
      const list = unwrapListStrict(payload)
      // A malformed snapshot is a failed read, not an authoritative empty list:
      // callers use it to retire held approvals.
      if (list === null) throw new Error('Malformed permission.list response')
      return list
    }),
    permissionReply: (sessionId, requestId, decision) => call(() => requireMethod(ctx.permission?.reply, 'permission.reply')
      .call(ctx.permission, { sessionID: sessionId, requestID: requestId, decision })),
    formList: sessionId => call(async () => {
      const formApi = ctx.session?.form ?? ctx.form
      if (typeof formApi?.list !== 'function') return []
      const list = unwrapListStrict(await formApi.list({ sessionID: sessionId }))
      // A malformed snapshot must not retire open forms during hydration.
      if (list === null) throw new Error('Malformed session.form.list response')
      return list
    }),
    formReply: (sessionId, formId, answer) => call(() => {
      const formApi = ctx.session?.form ?? ctx.form
      return requireMethod(formApi?.reply, 'session.form.reply')
        .call(formApi, { sessionID: sessionId, formID: formId, answer })
    }),
    formCancel: (sessionId, formId, message) => call(() => {
      const formApi = ctx.session?.form ?? ctx.form
      return requireMethod(formApi?.cancel, 'session.form.cancel')
        .call(formApi, { sessionID: sessionId, formID: formId, ...(message ? { message } : {}) })
    }),
    modelList: () => call(async () => unwrapData(
      await requireMethod(ctx.model?.list, 'model.list').call(ctx.model),
    )),
    modelDefault: () => call(async () => {
      const payload = await requireMethod(ctx.model?.default, 'model.default').call(ctx.model)
      if (!payload || typeof payload !== 'object') return null
      return Object.hasOwn(payload, 'data') ? (payload.data ?? null) : payload
    }),
    providerList: () => call(async () => unwrapData(
      await requireMethod(ctx.provider?.list, 'provider.list').call(ctx.provider),
    )),
    agentList: () => call(async () => unwrapData(
      await requireMethod(ctx.agent?.list, 'agent.list').call(ctx.agent),
    )),
    commandList: () => call(async () => {
      if (typeof ctx.command?.list !== 'function') return []
      return unwrapData(await ctx.command.list())
    }),
    skillList: () => call(async () => {
      if (typeof ctx.skill?.list !== 'function') return []
      return unwrapData(await ctx.skill.list())
    }),
    eventSubscribe: () => call(() => requireMethod(ctx.event?.subscribe, 'event.subscribe').call(ctx.event)),
  }
}
