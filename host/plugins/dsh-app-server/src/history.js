/**
 * Normalized DSH history page assembly.
 *
 * Port of `host/adapters/dsh/src/connection/history.rs`: turn folding
 * (`aggregate_turns`), projected-cursor sealing (`dsh-projected:<head>:<before>:
 * <emitted>`, replay removal), the page byte budget (4/5 of `max_bytes`, 4 KiB
 * floor), oldest-end trimming, and the reverse-page turn-boundary chase
 * results. Native page fetching, cut pinning inputs and retry seeding stay with
 * the caller; this module never performs I/O and never emits native events.
 *
 * The caller supplies the native page it already fetched:
 * `{events, headSeq, nextCursor, hasMore}` plus whether the profile supports
 * projected windows (`projectionWindows`). `buildHistoryPage` returns the
 * normalized RFC v1 history result fields.
 */

import { createProjection, normalizeEvent, projectMessages } from './projector.js'

/** RFC projection id carried by `session.history` results (contract §2.4). */
export const HISTORY_PROJECTION_ID = 'whalerein/app-server/v1'

const PROJECTED_CURSOR_PREFIX = 'dsh-projected:'
const RETRY_SEED_PAGE_LIMIT = 200
const RAW_BATCH_LIMIT = 200
const MAX_RAW_BATCHES = 6
const MAX_TURN_BATCHES = 64
const MAX_TURN_CHASE_BYTES = 8 * 1024 * 1024
const MIN_PAGE_BYTE_BUDGET = 4 * 1024

/** Paging bounds the caller needs for native batch widening / turn chasing. */
export const HISTORY_LIMITS = Object.freeze({
  RETRY_SEED_PAGE_LIMIT,
  RAW_BATCH_LIMIT,
  MAX_RAW_BATCHES,
  MAX_TURN_BATCHES,
  MAX_TURN_CHASE_BYTES,
})

/** The projected page cannot be represented within `limit` messages. */
export class HistoryTooLargeError extends Error {
  constructor(message = 'projected DSH history page exceeds the message bound') {
    super(message)
    this.name = 'HistoryTooLargeError'
  }
}

/** A projected cursor or history cut is malformed / no longer valid. */
export class HistoryCursorError extends Error {
  constructor(message = 'invalid projected DSH history cursor') {
    super(message)
    this.name = 'HistoryCursorError'
  }
}

// Unicode `White_Space` (Rust `str::trim`).
const WHITESPACE = /[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]/
const isWhitespace = character => WHITESPACE.test(character)

function trimWhitespace(value) {
  let start = 0
  let end = value.length
  while (start < end && isWhitespace(value[start])) start += 1
  while (end > start && isWhitespace(value[end - 1])) end -= 1
  return value.slice(start, end)
}

function utf8Length(value) {
  if (typeof value !== 'string') return 0
  let bytes = 0
  for (const character of value) {
    const code = character.codePointAt(0)
    bytes += code <= 0x7f ? 1 : code <= 0x7ff ? 2 : code <= 0xffff ? 3 : 4
  }
  return bytes
}

function get(value, key) {
  return value !== null && typeof value === 'object' ? value[key] : undefined
}

function asString(value) {
  return typeof value === 'string' ? value : undefined
}

function asU64(value) {
  return Number.isSafeInteger(value) && value >= 0 ? value : undefined
}

// ---------------------------------------------------------------------------
// Projected cursor
// ---------------------------------------------------------------------------

/** @returns {{head: number, before: number, emitted: number}} */
export function createProjectedCursor({ head, before, emitted }) {
  return { head, before, emitted }
}

export function encodeProjectedCursor(cursor) {
  return `${PROJECTED_CURSOR_PREFIX}${cursor.head}:${cursor.before}:${cursor.emitted}`
}

/**
 * Decode a projected cursor. Returns `null` for a non-projected cursor string
 * (plain positions stay valid) and throws `HistoryCursorError` when the
 * projected encoding is malformed or out of range.
 */
export function parseProjectedCursor(cursor) {
  if (typeof cursor !== 'string' || !cursor.startsWith(PROJECTED_CURSOR_PREFIX)) return null
  const match = /^(\d+):(\d+):(\d+)$/.exec(cursor.slice(PROJECTED_CURSOR_PREFIX.length))
  if (match === null) throw new HistoryCursorError()
  const head = Number(match[1])
  const before = Number(match[2])
  const emitted = Number(match[3])
  if (!Number.isSafeInteger(head) || !Number.isSafeInteger(before)
    || !Number.isSafeInteger(emitted)) throw new HistoryCursorError()
  if (head < 0 || before <= 0 || before > head + 1) throw new HistoryCursorError()
  return { head, before, emitted }
}

function normalizeProjectedCursor(value) {
  if (value === undefined || value === null) return null
  if (typeof value === 'string') return parseProjectedCursor(value)
  return value
}

function removeReplayed(messages, cursor) {
  if (cursor.emitted === 0) return
  let available = 0
  for (let index = messages.length - 1; index >= 0; index -= 1) {
    if (messages[index].lastSeq !== cursor.before - 1) break
    available += 1
  }
  if (available < cursor.emitted) {
    throw new HistoryCursorError('projected DSH history boundary changed')
  }
  messages.length -= cursor.emitted
}

// ---------------------------------------------------------------------------
// Turn folding
// ---------------------------------------------------------------------------

function mergeToolActivity(blocks, incoming) {
  if (incoming.call_id !== '') {
    const existing = blocks.find(block => block.type === 'tool_activity'
      && block.call_id === incoming.call_id)
    if (existing !== undefined) {
      if ((existing.name === '' || existing.name === 'Tool')
        && incoming.name !== '' && incoming.name !== 'Tool') {
        existing.name = incoming.name
      }
      if (existing.summary === undefined && incoming.summary !== undefined) {
        existing.summary = incoming.summary
      }
      if (incoming.progress !== undefined) existing.progress = incoming.progress
      const stages = existing.stages ?? []
      for (const stage of incoming.stages ?? []) {
        if (!stages.includes(stage)) stages.push(stage)
      }
      if (stages.length > 0) existing.stages = stages
      if (incoming.result !== undefined && incoming.result.length > 0) {
        existing.result = incoming.result
      }
      if (incoming.outcome !== 'unspecified') existing.outcome = incoming.outcome
      if (incoming.failure_code !== undefined) existing.failure_code = incoming.failure_code
      if (incoming.questions !== undefined && incoming.questions.length > 0) {
        existing.questions = incoming.questions
      }
      return
    }
  }
  blocks.push(incoming)
}

function createOpenTurn(seq, authored) {
  return {
    firstSeq: seq,
    lastSeq: seq,
    authored,
    lastAssistantId: undefined,
    blocks: [],
    textParts: [],
  }
}

function finishOpenTurn(turn) {
  const message = {
    message_id: turn.lastAssistantId ?? `turn-${turn.firstSeq}`,
    role: 'assistant',
    authored_at_unix_ms: turn.authored,
    text: turn.textParts.join('\n\n'),
  }
  if (turn.blocks.length > 0) message.blocks = turn.blocks
  return { firstSeq: turn.firstSeq, lastSeq: turn.lastSeq, message }
}

function appendAssistantBlocks(turn, blocks) {
  for (const block of blocks) {
    if (block.type === 'tool_activity') mergeToolActivity(turn.blocks, block)
    else turn.blocks.push(block)
  }
}

/**
 * Fold raw durable events into turn-level messages: one assistant row per turn
 * (reasoning + tool calls/results + reply text merged), while user and notice
 * rows stay separate.
 *
 * @returns {{firstSeq: number, lastSeq: number, message: object}[]}
 */
export function aggregateTurns(events, projection) {
  const out = []
  let openTurn
  for (const raw of events ?? []) {
    const event = normalizeEvent(raw)
    if (event === null) continue
    if (event.type === 'turn/start' && openTurn !== undefined) {
      out.push(finishOpenTurn(openTurn))
      openTurn = undefined
    }
    for (const message of projectMessages(projection, event)) {
      if (message.role === 'assistant' || message.role === 'tool') {
        openTurn ??= createOpenTurn(event.seq, message.authored_at_unix_ms)
        openTurn.lastSeq = event.seq
        openTurn.authored = Math.max(openTurn.authored, message.authored_at_unix_ms)
        if (message.role === 'assistant') {
          openTurn.lastAssistantId = message.message_id
          if (trimWhitespace(message.text) !== '') openTurn.textParts.push(message.text)
        }
        appendAssistantBlocks(openTurn, message.blocks ?? [])
      } else {
        if (openTurn !== undefined) {
          out.push(finishOpenTurn(openTurn))
          openTurn = undefined
        }
        out.push({ firstSeq: event.seq, lastSeq: event.seq, message })
      }
    }
    if (event.type === 'turn/end' && openTurn !== undefined) {
      out.push(finishOpenTurn(openTurn))
      openTurn = undefined
    }
  }
  if (openTurn !== undefined) out.push(finishOpenTurn(openTurn))
  return out
}

// ---------------------------------------------------------------------------
// Page budgeting
// ---------------------------------------------------------------------------

/** Page byte budget: 4/5 of `max_bytes` with a 4 KiB floor; `max_bytes = 0` is unbounded. */
export function byteBudgetFor(maxBytes) {
  if (maxBytes > 0) return Math.max(Math.floor(maxBytes * 4 / 5), MIN_PAGE_BYTE_BUDGET)
  return Number.POSITIVE_INFINITY
}

/** Rough encoded-byte estimate for one projected message (UTF-8 bytes). */
export function estimatedMessageBytes(message) {
  let bytes = 128 + utf8Length(message.message_id) + utf8Length(message.role)
    + utf8Length(message.text)
  for (const block of message.blocks ?? []) {
    bytes += 64
    if (block.type === 'text' || block.type === 'reasoning') {
      bytes += utf8Length(block.text)
      continue
    }
    if (block.type === 'tool_activity') {
      bytes += utf8Length(block.call_id) + utf8Length(block.name)
        + utf8Length(block.summary) + utf8Length(block.progress)
        + utf8Length(block.failure_code)
      for (const part of block.result ?? []) {
        if (part.type === 'text') bytes += utf8Length(part.text) + 32
      }
      continue
    }
    if (block.type === 'notice') {
      bytes += utf8Length(block.summary)
      continue
    }
    if (block.type === 'attachment') {
      bytes += utf8Length(block.name) + utf8Length(block.media_type) + 64
    }
  }
  return bytes
}

/**
 * True when `events` begins on a clean turn boundary; internal context
 * injections can occur mid-turn and are not boundaries.
 */
export function startsOnTurnBoundary(events) {
  const first = (events ?? [])[0]
  if (first === undefined) return true
  const type = asString(get(first, 'type'))
  if (type === 'turn/start') return true
  if (type !== 'user/message') return false
  return asString(get(get(get(first, 'data'), 'source'), 'kind')) === 'user'
}

/**
 * Turns whose `step/end` or `turn/end` is not preceded by a turn boundary
 * within `events` (`undefined` stands for a missing turn number).
 */
export function unresolvedRetryTurns(events) {
  const closed = new Set()
  const needed = new Set()
  for (const raw of events ?? []) {
    const type = asString(get(raw, 'type'))
    const data = get(raw, 'data')
    if (type === 'turn/start') {
      const turn = asU64(get(data, 'turn'))
      if (turn !== undefined) closed.add(turn)
      continue
    }
    if (type !== 'step/end' && type !== 'turn/end') continue
    const turn = asU64(get(data, 'turn')) ?? null
    if (!closed.has(turn)) needed.add(turn)
    if (type === 'turn/end') closed.add(turn)
  }
  return needed
}

/**
 * Budget one aggregated page within both `limit` and `maxBytes`, trimming only
 * from the oldest end. Mutates `entries`; returns the continuation cursor, or
 * `null` when nothing was trimmed.
 */
export function retainNewest(entries, limit, maxBytes, head, previousCursor) {
  if (entries.length === 0) return null
  const previous = normalizeProjectedCursor(previousCursor)
  const budget = byteBudgetFor(maxBytes)
  let retained = 0
  let totalBytes = 0
  let start = entries.length
  while (start > 0 && retained < limit) {
    const nextBytes = estimatedMessageBytes(entries[start - 1].message)
    if (retained > 0 && totalBytes + nextBytes > budget) break
    start -= 1
    retained += 1
    totalBytes += nextBytes
  }
  if (start === 0) return null
  const firstRetained = entries[start].firstSeq
  let cursor
  if (entries[start - 1].lastSeq === firstRetained) {
    let retainedAtBoundary = 0
    while (start + retainedAtBoundary < entries.length
      && entries[start + retainedAtBoundary].firstSeq === firstRetained) {
      retainedAtBoundary += 1
    }
    const before = firstRetained + 1
    const emittedBefore = previous !== null && previous.before === before
      ? previous.emitted
      : 0
    cursor = createProjectedCursor({
      head,
      before,
      emitted: emittedBefore + retainedAtBoundary,
    })
  } else {
    cursor = createProjectedCursor({ head, before: firstRetained, emitted: 0 })
  }
  entries.splice(0, start)
  return encodeProjectedCursor(cursor)
}

// ---------------------------------------------------------------------------
// Page assembly
// ---------------------------------------------------------------------------

/**
 * Build one normalized `session.history` page from a native page the caller
 * already fetched and seeded.
 *
 * `reverse` (default `true`) is the native backward-read mode: forward reads
 * pass `reverse: false` so trimming/byte budgets do not apply.
 * `entries` may carry an already-folded forward page (one turn-folding pass
 * over the native window, then sliced to `limit` by the caller); reverse
 * pages always fold their own events.
 *
 * @returns {{messages: object[], next_cursor?: string, has_more: boolean,
 *   head_seq?: number, projection_id: string}}
 * @throws {HistoryTooLargeError} the page exceeds `limit` messages (map to
 *   response_too_large), or a reverse page starts inside a turn while more
 *   history exists.
 * @throws {HistoryCursorError} malformed/replayed cursor, missing cut, or a
 *   native page that claims more history without a continuation cursor.
 */
export function buildHistoryPage({
  events,
  projection,
  limit,
  maxBytes = 0,
  headSeq,
  nextCursor,
  hasMore,
  projectionWindows = false,
  previousCursor = null,
  reverse = true,
  entries,
}) {
  const effectiveLimit = Math.min(Math.max(limit ?? 1, 1), 500)
  const more = hasMore === true
  const previous = normalizeProjectedCursor(previousCursor)
  const effectiveProjection = projection ?? createProjection()
  if (previous !== null && previous.head !== headSeq) {
    throw new HistoryCursorError('projected DSH history cut changed')
  }
  if (more && (nextCursor === undefined || nextCursor === null)) {
    throw new HistoryCursorError('DSH history did not provide a continuation')
  }
  const messages = entries ?? aggregateTurns(events, effectiveProjection)
  if (previous !== null) removeReplayed(messages, previous)
  let cursor = nextCursor ?? undefined
  let complete = !more
  if (projectionWindows && reverse) {
    if (more && !startsOnTurnBoundary(events)) {
      // Emitting a partial turn would let the older page re-project another
      // segment of the same native turn under a new message id.
      throw new HistoryTooLargeError('projected DSH history page starts inside a turn')
    }
    if (messages.length > effectiveLimit || maxBytes > 0) {
      if (headSeq === undefined || headSeq === null) {
        throw new HistoryCursorError('DSH history cut is missing')
      }
      const trimmed = retainNewest(messages, effectiveLimit, maxBytes, headSeq, previous)
      if (trimmed !== null) {
        cursor = trimmed
        complete = false
      }
    }
  }
  if (messages.length > effectiveLimit) throw new HistoryTooLargeError()
  return {
    messages: messages.map(entry => entry.message),
    next_cursor: cursor,
    has_more: !complete,
    head_seq: headSeq ?? undefined,
    projection_id: HISTORY_PROJECTION_ID,
  }
}
