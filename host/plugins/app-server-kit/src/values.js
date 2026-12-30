/**
 * Generic value helpers shared by kit consumers. Product semantics (selection
 * normalization, native error tables) stay in the product.
 */

import { createHash } from 'node:crypto'

import { ERROR, MAX_FRAME_BYTES, RpcError, rpcError } from './constants.js'

/** Bytes available to a single page payload inside one frame. */
export const PAGE_BUDGET = MAX_FRAME_BYTES - 16 * 1024

/** Canonical watch address for a session. */
export const addressOf = sessionId => ({ kind: 'session', sessionId })

/** SHA-256 hex digest of the JSON encoding of `value`. */
export const fingerprint = value => createHash('sha256').update(JSON.stringify(value)).digest('hex')

const FINGERPRINT = /^[0-9a-f]{64}$/

/** True when `value` looks like a {@link fingerprint}. */
export const isFingerprint = value => typeof value === 'string' && FINGERPRINT.test(value)

/** Validate a required, non-empty string parameter. */
export function requiredString(value, name) {
  if (typeof value !== 'string' || value.length === 0) {
    throw rpcError(ERROR.INVALID_PARAMS, `invalid ${name}`)
  }
  return value
}

/** Validate an optional integer parameter inside an inclusive range. */
export function optionalNumber(value, name, { min = 0, max = Number.MAX_SAFE_INTEGER } = {}) {
  if (value !== undefined && (!Number.isSafeInteger(value) || value < min || value > max)) {
    throw rpcError(ERROR.INVALID_PARAMS, `invalid ${name}`)
  }
  return value
}

/** Validate and return a required `session_id` parameter. */
export function sessionIdOf(params) {
  return requiredString(params.session_id, 'session_id')
}

/** Encode an opaque array cursor as base64url. */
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

/** Combine a client signal with a per-call controller. */
export function callSignal(client, controller) {
  return AbortSignal.any([client.signal, controller.signal])
}

/**
 * Trim `items` to the largest prefix (or suffix) whose JSON encoding fits in
 * one page. Throws `tooLargeCode` when no single item fits.
 */
export function boundedItems(items, { fromEnd = false, tooLargeCode = ERROR.LIMIT_EXCEEDED, pageBudget = PAGE_BUDGET } = {}) {
  let bytes = 0
  let index = 0
  while (index < items.length) {
    const item = items[fromEnd ? items.length - 1 - index : index]
    bytes += Buffer.byteLength(JSON.stringify(item)) + 1
    if (bytes > pageBudget) break
    index += 1
  }
  if (index === 0 && items.length > 0) {
    throw rpcError(tooLargeCode, 'one page item exceeds the frame limit')
  }
  return fromEnd ? items.slice(items.length - index) : items.slice(0, index)
}

/** Canonical sentinel cursor for reading history from the start. */
export const HISTORY_START_CURSOR = 'history-start'

/** Canonical sentinel cursor for reading history from the latest end. */
export const HISTORY_END_CURSOR = 'history-end'

const SEQ_CURSOR = /^seq:(-?\d{1,15})$/

/**
 * Format an App Server Protocol v1 native sequence cursor (`seq:<n>`).
 * Used on `history.batch` and cut positions so the Rust adapter can pass
 * `through_seq` without plugin-specific cursor drift.
 */
export function seqCursor(seq) {
  if (!Number.isSafeInteger(seq) || seq < 0) {
    throw rpcError(ERROR.INVALID_PARAMS, 'invalid sequence cursor')
  }
  return `seq:${seq}`
}

/**
 * Parse a protocol-standard sequence or sentinel cursor (`history-start`,
 * `history-end`, or `seq:<n>`). Returns `null` for non-standard opaque plugin
 * cursors so callers can fall back to product-specific formats.
 */
export function parseSeqCursor(value) {
  if (typeof value !== 'string') return null
  if (value === HISTORY_START_CURSOR) return { kind: 'start', seq: 0 }
  if (value === HISTORY_END_CURSOR) return { kind: 'end', seq: null }
  const match = SEQ_CURSOR.exec(value)
  if (!match) return null
  const position = Number(match[1])
  if (!Number.isSafeInteger(position) || position < -1) {
    throw rpcError(ERROR.INVALID_PARAMS, 'invalid cursor')
  }
  return { kind: 'seq', seq: position === -1 ? 0 : position }
}

/** Re-throw `error` as an RpcError, mapping unknown failures to `unavailable`. */
export function asRpcError(error) {
  if (error instanceof RpcError) return error
  return rpcError(ERROR.UNAVAILABLE, 'unavailable')
}
