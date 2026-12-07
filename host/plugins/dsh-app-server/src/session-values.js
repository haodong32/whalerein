import { createHash } from 'node:crypto'

import { ERROR, MAX_FRAME_BYTES, RpcError, rpcError } from './constants.js'

// Allow space for the JSON-RPC response or event envelope around the payload.
export const PAGE_BUDGET = MAX_FRAME_BYTES - 16 * 1024

export const addressOf = sessionId => ({ kind: 'session', sessionId })
export const fingerprint = value => createHash('sha256').update(JSON.stringify(value)).digest('hex')

export function requiredString(value, name) {
  if (typeof value !== 'string' || value.length === 0) {
    throw rpcError(ERROR.INVALID_PARAMS, `invalid ${name}`)
  }
  return value
}

export function optionalNumber(value, name, { min = 0, max = Number.MAX_SAFE_INTEGER } = {}) {
  if (value !== undefined && (!Number.isSafeInteger(value) || value < min || value > max)) {
    throw rpcError(ERROR.INVALID_PARAMS, `invalid ${name}`)
  }
  return value
}

export function sessionIdOf(params) {
  return requiredString(params.session_id, 'session_id')
}

export function cursorFor(value) {
  return Buffer.from(JSON.stringify(value)).toString('base64url')
}

/**
 * Decode the canonical cursor representation. Callers still validate its kind,
 * owner and position against the native session or inventory.
 */
export function readCursor(value) {
  try {
    const decoded = JSON.parse(Buffer.from(value, 'base64url').toString())
    if (value.length <= 1024 && Array.isArray(decoded) && cursorFor(decoded) === value) return decoded
  } catch {
    // Malformed cursor.
  }
  throw rpcError(ERROR.INVALID_PARAMS, 'invalid cursor')
}

export function callSignal(client, controller) {
  return AbortSignal.any([client.signal, controller.signal])
}

export function normalizeSelection(selection) {
  if (!selection?.provider || !selection?.model) return null
  return {
    provider: selection.provider,
    model: selection.model,
    ...(selection.reasoningEffort === undefined ? {} : { effort: selection.reasoningEffort }),
  }
}

const nativeErrors = new Map([
  ['gateway/bad-request', ERROR.INVALID_PARAMS],
  ['gateway/unauthorized', ERROR.UNAUTHORIZED],
  ['session/attachment-invalid', ERROR.INVALID_PARAMS],
  ['session/invalid-time-zone', ERROR.INVALID_PARAMS],
  ['session/fork-unavailable', ERROR.GUARD_MISMATCH],
  ['session/not-found', ERROR.NOT_FOUND],
  ['session/queue-item-not-found', ERROR.NOT_FOUND],
  ['session/steer-unavailable', ERROR.GUARD_MISMATCH],
  ['BAD_ANSWER', ERROR.INVALID_PARAMS],
  ['REPLY_QUEUED', ERROR.ALREADY_RESOLVED],
  ['CALLER_NOT_LIVE', ERROR.NOT_FOUND],
  ['DELEGATED_CALLER', ERROR.NOT_FOUND],
])

export function nativeError(error) {
  if (error instanceof RpcError) return error
  const code = nativeErrors.get(error?.code) ?? ERROR.UNAVAILABLE
  const messages = {
    [ERROR.INVALID_PARAMS]: 'invalid native request',
    [ERROR.NOT_FOUND]: 'native target not found',
    [ERROR.GUARD_MISMATCH]: 'native target changed',
    [ERROR.ALREADY_RESOLVED]: 'native request already resolved',
    [ERROR.UNAVAILABLE]: 'native service unavailable',
    [ERROR.UNAUTHORIZED]: 'native authorization failed',
  }
  return rpcError(code, messages[code])
}
