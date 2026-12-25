import { createHash } from 'node:crypto'

import { ERROR, MAX_FRAME_BYTES, RpcError, rpcError } from './constants.js'

// Allow space for the JSON-RPC response or event envelope around the payload.
export const PAGE_BUDGET = MAX_FRAME_BYTES - 16 * 1024

export const addressOf = sessionId => ({ kind: 'session', sessionId })
export const fingerprint = value => createHash('sha256').update(JSON.stringify(value)).digest('hex')
const FINGERPRINT = /^[0-9a-f]{64}$/
export const isFingerprint = value => typeof value === 'string' && FINGERPRINT.test(value)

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
 * owner and position against the native session or inventory. When `length`
 * is supplied, the decoded tuple must have exactly that arity.
 */
export function readCursor(value, length) {
  try {
    const decoded = JSON.parse(Buffer.from(value, 'base64url').toString())
    if (value.length <= 1024 && Array.isArray(decoded)
        && (length === undefined || decoded.length === length) && cursorFor(decoded) === value) return decoded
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
  // Definite DSH 0.3 rejections prove the request did not execute. Failures
  // that can follow a mutation (for example workspace attachment or
  // gateway/internal) stay unlisted so the caller keeps uncertainty.
  ['agent-preset/conflict', ERROR.INVALID_PARAMS],
  ['agent-preset/invalid', ERROR.INVALID_PARAMS],
  ['agent-preset/locked', ERROR.GUARD_MISMATCH],
  ['agent-preset/no-default', ERROR.INVALID_PARAMS],
  ['agent-preset/not-found', ERROR.INVALID_PARAMS],
  ['session/agent-busy', ERROR.GUARD_MISMATCH],
  ['session/conflict', ERROR.GUARD_MISMATCH],
  ['session/migration-required', ERROR.ALREADY_RESOLVED],
  ['session/model-unavailable', ERROR.INVALID_PARAMS],
  ['session/title-invalid', ERROR.INVALID_PARAMS],
  ['session/writer-held', ERROR.GUARD_MISMATCH],
  ['subagent/not-found', ERROR.NOT_FOUND],
  ['subagent/unauthorized', ERROR.UNAUTHORIZED],
  ['BAD_ANSWER', ERROR.INVALID_PARAMS],
  ['REPLY_QUEUED', ERROR.ALREADY_RESOLVED],
  ['CALLER_NOT_LIVE', ERROR.NOT_FOUND],
  ['DELEGATED_CALLER', ERROR.NOT_FOUND],
])

// Native placement and preset lookup can run again while mounting the preset
// after the Session header is written, so those failures stay uncertain for
// creation. A missing default or preset roster conflict is proven before any
// write and can name the create-preset rejection.
const createUncertainErrors = new Set([
  'agent-preset/not-found', 'agent-preset/invalid', 'workspace/not-found',
])
const createPresetErrors = new Set(['agent-preset/conflict', 'agent-preset/no-default'])

const nativeMessages = new Map([
  ['agent-preset/conflict', 'native agent preset is unavailable'],
  ['agent-preset/invalid', 'native agent preset is invalid'],
  ['agent-preset/locked', 'native session preset is fixed'],
  ['agent-preset/no-default', 'native agent preset is unavailable'],
  ['agent-preset/not-found', 'native agent preset is unavailable'],
  ['session/agent-busy', 'native session is busy'],
  ['session/conflict', 'native session conflicts with the request'],
  ['session/migration-required', 'native session migration is required'],
  ['session/model-unavailable', 'native model is unavailable'],
  ['session/writer-held', 'native session is busy'],
])

export function nativeError(error, method) {
  if (error instanceof RpcError) return error
  const native = error?.code
  if (method === 'session.create') {
    if (createUncertainErrors.has(native)) return rpcError(ERROR.UNAVAILABLE, 'native service unavailable')
    if (createPresetErrors.has(native)) {
      return rpcError(ERROR.CREATE_PRESET_NOT_FOUND, 'requested agent preset is unavailable')
    }
  }
  const code = nativeErrors.get(native) ?? ERROR.UNAVAILABLE
  const messages = {
    [ERROR.INVALID_PARAMS]: 'invalid native request',
    [ERROR.NOT_FOUND]: 'native target not found',
    [ERROR.GUARD_MISMATCH]: 'native target changed',
    [ERROR.ALREADY_RESOLVED]: 'native request already resolved',
    [ERROR.UNAVAILABLE]: 'native service unavailable',
    [ERROR.UNAUTHORIZED]: 'native authorization failed',
  }
  const message = nativeMessages.get(native) ?? messages[code]
  return rpcError(code, message)
}
