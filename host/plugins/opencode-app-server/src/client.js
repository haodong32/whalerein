/**
 * Thin adapter over the OpenCode v1 SDK client used by the plugin.
 *
 * The shipped generated client can return either the unwrapped payload or the
 * hey-api result tuple `{data, error, request, response}` depending on the build
 * and call options, so this adapter accepts both shapes and maps native HTTP
 * failures onto the protocol's fixed error table. Product code never touches a
 * native client result directly.
 */

import { ERROR, rpcError } from '@whalerein/app-server-kit'

const STATUS_MESSAGES = Object.freeze({
  [ERROR.NOT_FOUND]: 'not_found',
  [ERROR.INVALID_PARAMS]: 'invalid_params',
  [ERROR.UNAUTHORIZED]: 'unauthorized',
  [ERROR.GUARD_MISMATCH]: 'guard_mismatch',
  [ERROR.UNAVAILABLE]: 'unavailable',
})

function isResultTuple(value) {
  return Boolean(
    value
    && typeof value === 'object'
    && !Array.isArray(value)
    && Object.hasOwn(value, 'data')
    && (Object.hasOwn(value, 'request') || Object.hasOwn(value, 'response') || Object.hasOwn(value, 'error')),
  )
}

/** Return the payload of an SDK call result (tuple or already unwrapped). */
export function unwrapResult(result) {
  return isResultTuple(result) ? result.data : result
}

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
 * Map a native failure onto the protocol error table. An already classified
 * `RpcError` passes through unchanged; `overrides` lets one call pick a more
 * precise code for a native status (for example a native `400` on fork is a
 * position guard mismatch, not a parameter error).
 */
export function classifyError(error, overrides = {}, fallbackStatus) {
  if (error && error.name === 'RpcError' && Number.isInteger(error.code) && error.code < 0) return error
  const status = statusOf(error) ?? (Number.isSafeInteger(fallbackStatus) ? fallbackStatus : undefined)
  const override = status === undefined ? undefined : overrides[status]
  if (override !== undefined) return rpcError(override, STATUS_MESSAGES[override] ?? 'unavailable')
  if (status === 404) return rpcError(ERROR.NOT_FOUND, 'not_found')
  if (status === 400 || status === 422) return rpcError(ERROR.INVALID_PARAMS, 'invalid_params')
  if (status === 401 || status === 403) return rpcError(ERROR.UNAUTHORIZED, 'unauthorized')
  return rpcError(ERROR.UNAVAILABLE, 'unavailable')
}

function scoped(directory) {
  return typeof directory === 'string' && directory.length > 0 ? { query: { directory } } : {}
}

/**
 * Wrap the native OpenCode client. Every call is scoped to the instance's
 * directory so a plugin can never act on another project's instance.
 */
export function createClient(raw, directory) {
  if (!raw || typeof raw !== 'object') throw new TypeError('OpenCode app server requires an OpenCode client')
  const scope = scoped(directory)

  async function call(run, overrides) {
    let result
    try {
      result = await run()
    } catch (error) {
      // A programming error (missing native API on an unexpected client shape)
      // is not a native failure and must not be reported as `unavailable`.
      if (error instanceof TypeError) throw error
      throw classifyError(error, overrides)
    }
    if (isResultTuple(result)) {
      if (result.error !== undefined && result.error !== null) {
        throw classifyError(result.error, overrides, result.response?.status)
      }
      return result.data
    }
    return result
  }

  function requireMethod(value, name) {
    if (typeof value !== 'function') throw new TypeError(`OpenCode app server requires the OpenCode ${name} API`)
    return value
  }

  return {
    directory,
    pathGet: () => call(() => requireMethod(raw.path?.get, 'path.get').call(raw.path)),
    sessionList: () => call(() => requireMethod(raw.session?.list, 'session.list').call(raw.session, { ...scope })),
    sessionStatus: () => call(() => requireMethod(raw.session?.status, 'session.status').call(raw.session, { ...scope })),
    sessionMessages: sessionId => call(() => requireMethod(raw.session?.messages, 'session.messages').call(raw.session, {
      path: { id: sessionId },
      ...scope,
    })),
    sessionCreate: body => call(() => requireMethod(raw.session?.create, 'session.create').call(raw.session, {
      body,
      ...scope,
    })),
    promptAsync: (sessionId, body) => call(() => requireMethod(raw.session?.promptAsync, 'session.promptAsync').call(raw.session, {
      path: { id: sessionId },
      body,
      ...scope,
    })),
    abort: sessionId => call(() => requireMethod(raw.session?.abort, 'session.abort').call(raw.session, {
      path: { id: sessionId },
      ...scope,
    })),
    fork: (sessionId, body) => call(() => requireMethod(raw.session?.fork, 'session.fork').call(raw.session, {
      path: { id: sessionId },
      body,
      ...scope,
    }), { 400: ERROR.GUARD_MISMATCH }),
    replyPermission: (sessionId, permissionId, response) => call(() => requireMethod(
      raw.postSessionIdPermissionsPermissionId,
      'permission reply',
    ).call(raw, { path: { id: sessionId, permissionID: permissionId }, body: { response }, ...scope })),
    providers: () => call(() => requireMethod(raw.config?.providers, 'config.providers').call(raw.config, { ...scope })),
    configGet: () => call(() => requireMethod(raw.config?.get, 'config.get').call(raw.config, { ...scope })),
    agents: () => call(() => requireMethod(raw.app?.agents, 'app.agents').call(raw.app, { ...scope })),
  }
}
