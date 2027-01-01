/**
 * Normalized `session.history` paging.
 *
 * OpenCode exposes committed messages as an append-only array with no cursor,
 * head position or sequence of its own, so the plugin synthesizes a stable
 * position: `head` is the message count at the page cut and message `i` has
 * synthetic sequence `i + 1`. Cursors are opaque to clients:
 *
 * - `oc:<head>:<before>` — older-page cursor bound to the cut and its
 *   end-exclusive index;
 * - `ocf:<head>:<after>` — forward-repair continuation after `after_seq`.
 *
 * The page is bounded by `limit` (1-500) and by one protocol frame; a single
 * message that cannot fit is `-32015 response_too_large`. A cursor whose pinned
 * head no longer matches the source is `-32005 guard_mismatch`.
 *
 * `max_bytes` is the adapter-only caller tuning budget: backward pages stop
 * adding older messages once the next one would exceed `byteBudgetFor` (4/5 of
 * the requested bytes with a 4 KiB floor), while a single newest message is
 * always retained so clients can make progress. `max_bytes = 0` (or absent)
 * disables the caller byte trim; forward repair ignores it.
 */

import {
  ERROR, PAGE_BUDGET, parseSeqCursor, rpcError,
} from '@whalerein/app-server-kit'

import {
  DEFAULT_HISTORY_LIMIT, MAX_HISTORY_LIMIT, PROTOCOL_PROJECTION,
} from './constants.js'

const BACKWARD_CURSOR = /^oc:(\d{1,9}):(\d{1,9})$/
const FORWARD_CURSOR = /^ocf:(\d{1,9}):(\d{1,9})$/
const MIN_PAGE_BYTE_BUDGET = 4 * 1024

export const HISTORY_PROJECTION_ID = PROTOCOL_PROJECTION

/** Encode the opaque older-page cursor for a cut and end-exclusive index. */
export function encodeHistoryCursor({ head, before }) {
  return `oc:${head}:${before}`
}

/** Encode the opaque forward-repair cursor. */
export function encodeForwardCursor({ head, after }) {
  return `ocf:${head}:${after}`
}

/** Decode and structurally validate a history cursor. */
export function decodeHistoryCursor(value) {
  if (typeof value !== 'string') throw rpcError(ERROR.INVALID_PARAMS, 'invalid cursor')
  const standard = parseSeqCursor(value)
  if (standard !== null) {
    if (standard.kind === 'end') return { forward: false, head: null, before: null }
    return { forward: true, head: null, after: standard.seq }
  }
  const backward = BACKWARD_CURSOR.exec(value)
  if (backward) {
    return { forward: false, head: Number(backward[1]), before: Number(backward[2]) }
  }
  const forward = FORWARD_CURSOR.exec(value)
  if (forward) {
    return { forward: true, head: Number(forward[1]), after: Number(forward[2]) }
  }
  throw rpcError(ERROR.INVALID_PARAMS, 'invalid cursor')
}

function optionalInteger(value, name, { min, max }) {
  if (value === undefined || value === null) return undefined
  if (!Number.isSafeInteger(value) || value < min || value > max) {
    throw rpcError(ERROR.INVALID_PARAMS, `invalid ${name}`)
  }
  return value
}

function pageBytes(messages) {
  let bytes = 0
  for (const message of messages) bytes += Buffer.byteLength(JSON.stringify(message)) + 1
  return bytes
}

function responseTooLarge() {
  return rpcError(ERROR.RESPONSE_TOO_LARGE, 'response_too_large')
}

function guardMismatch() {
  return rpcError(ERROR.GUARD_MISMATCH, 'guard_mismatch')
}

/** Validate the adapter-only `max_bytes` tuning parameter (`0`/absent = unbounded). */
export function parseMaxBytes(value) {
  return optionalInteger(value, 'max_bytes', { min: 0, max: Number.MAX_SAFE_INTEGER }) ?? 0
}

/** Page byte budget: 4/5 of `max_bytes` with a 4 KiB floor; `0` is unbounded. */
export function byteBudgetFor(maxBytes) {
  if (maxBytes > 0) return Math.max(Math.floor(maxBytes * 4 / 5), MIN_PAGE_BYTE_BUDGET)
  return Number.POSITIVE_INFINITY
}

function trimToBudget(messages, start, byteBudget) {
  // A reverse page drops its oldest messages until both the frame budget and
  // the caller's byte budget fit. A single newest message over the caller
  // budget is retained so the client can still progress; a single message over
  // the frame budget cannot progress by retrying.
  let index = start
  let page = messages.slice(index)
  while (page.length > 0) {
    const bytes = pageBytes(page)
    if (page.length === 1) {
      if (bytes > PAGE_BUDGET) throw responseTooLarge()
      break
    }
    if (bytes <= PAGE_BUDGET && bytes <= byteBudget) break
    index += 1
    page = messages.slice(index)
  }
  return { start: index, messages: page }
}

/**
 * Build one normalized history page.
 *
 * @param {object} options
 * @param {object[]} options.messages normalized messages, oldest first
 * @param {object} [options.params] raw `session.history` params
 * @returns {{messages: object[], head_seq: number, has_more: boolean,
 *   next_cursor?: string, projection_id: string}}
 */
export function buildHistoryPage({ messages, params = {} }) {
  const head = messages.length
  const limit = optionalInteger(params.limit, 'limit', { min: 1, max: MAX_HISTORY_LIMIT }) ?? DEFAULT_HISTORY_LIMIT
  const byteBudget = byteBudgetFor(parseMaxBytes(params.max_bytes))
  const throughSeq = optionalInteger(params.through_seq, 'through_seq', { min: -1, max: head })
  const beforeSeq = optionalInteger(params.before_seq, 'before_seq', { min: 0, max: head })
  const afterSeq = optionalInteger(params.after_seq, 'after_seq', { min: -1, max: head })
  const cursor = params.cursor === undefined || params.cursor === null ? undefined : decodeHistoryCursor(params.cursor)
  const forward = afterSeq !== undefined || cursor?.forward === true
  if (forward && (beforeSeq !== undefined || (throughSeq !== undefined && afterSeq !== undefined))) {
    throw rpcError(ERROR.INVALID_PARAMS, 'invalid history window')
  }
  if (afterSeq !== undefined && cursor !== undefined) {
    throw rpcError(ERROR.INVALID_PARAMS, 'invalid history window')
  }
  const cut = throughSeq !== undefined && throughSeq !== -1 ? throughSeq : head
  if (cursor !== undefined && cursor.head !== null && cursor.head !== cut) throw guardMismatch()

  if (forward) {
    let base
    if (cursor?.forward) {
      base = cursor.after
    } else {
      base = afterSeq === -1 ? 0 : afterSeq
    }
    if (base > cut) throw rpcError(ERROR.INVALID_PARAMS, 'invalid after_seq')
    let end = Math.min(cut, base + limit)
    let page = messages.slice(base, end)
    while (page.length > 0 && pageBytes(page) > PAGE_BUDGET) {
      if (page.length === 1) throw responseTooLarge()
      page = page.slice(0, -1)
      end -= 1
    }
    const hasMore = end < cut
    return {
      messages: page,
      head_seq: cut,
      has_more: hasMore,
      ...(hasMore ? { next_cursor: encodeForwardCursor({ head: cut, after: end }) } : {}),
      projection_id: HISTORY_PROJECTION_ID,
    }
  }

  let end = cut
  if (cursor !== undefined && cursor.before !== null) end = cursor.before
  else if (beforeSeq !== undefined) end = beforeSeq
  if (end > cut) throw rpcError(ERROR.INVALID_PARAMS, 'invalid before position')
  const start = Math.max(0, end - limit)
  const trimmed = trimToBudget(messages.slice(0, end), start, byteBudget)
  const page = trimmed.messages
  const hasMore = trimmed.start > 0
  return {
    messages: page,
    head_seq: cut,
    has_more: hasMore,
    ...(hasMore ? { next_cursor: encodeHistoryCursor({ head: cut, before: trimmed.start }) } : {}),
    projection_id: HISTORY_PROJECTION_ID,
  }
}
