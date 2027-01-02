/**
 * DSH → WhaleRein App Server Protocol v1 projector.
 *
 * Direct port of the durable-event / live-watch projection that used to live in
 * `host/adapters/dsh/src/events.rs` and the follow/watch state machine in
 * `host/adapters/dsh/src/connection.rs` (`Watch::follow`, `TurnTracking`), plus
 * the plugin's 70 ms assistant-settlement hoist. Native DSH events and frames
 * only ever enter this module as arguments; the public output is normalized
 * RFC v1 `Message` objects and `{method, params}` notification payloads.
 *
 * Public API (stable for the plugin wiring):
 * - `createProjection()` / `observeEvent()` / `projectMessages()` — retry state
 *   machine, per-event message projection (folded turns live in `history.js`).
 * - `createWatchState()` / `projectWatchSnapshot()` / `projectWatchFrame()` —
 *   one live watch: revision gate, turn tracking, settlement hoist, history
 *   cursor, and the RFC v1 live/history/run-phase notifications.
 * - `createReplyScanner()` / `replyEvidence()` — `session.message_reply`
 *   correlation over native durable events.
 * - helpers reused by the queue/history paths: `contentText`, `contentBlocks`,
 *   `queueContentBlocks`, plus the pure classification helpers.
 *
 * Everything here is synchronous and timer-free. A held settlement is exposed
 * through `state.settlementPending`; the watch bridge is responsible for
 * scheduling the 70 ms flush and for calling `{type:'flush'}` before close.
 */

import { summarizeToolArguments } from './tool-summary.js'

const REPLY_PROJECTION_ID = 'whalerein/dsh/v1'
const CONTEXT_LABEL = new Map([
  ['agent-message', 'Agent context updated'],
  ['subagent-settled', 'Subagent context updated'],
  ['plan-mode', 'Plan mode context updated'],
  ['schedule', 'Schedule context updated'],
  ['compact-checkpoint', 'Compaction checkpoint updated'],
  ['team-message', 'Team context updated'],
  ['goal', 'Goal context updated'],
  ['session-reference', 'Session reference context updated'],
  ['webhook', 'Webhook context updated'],
])

const HISTORY_CONTENT_BLOCK_BYTES = 128 * 1024
const TOOL_RESULT_BYTES = 4 * 1024
// Serialized budget for one projected message's content: the bounded `blocks`
// plus the `text` display fallback. Keeping it far below PAGE_BUDGET (8 MiB -
// 16 KiB) guarantees an accepted prompt or assistant message stays
// representable in history pages and live `history.batch` frames, with room
// for the transport envelope and JSON escaping.
const HISTORY_MESSAGE_CONTENT_BYTES = 2 * 1024 * 1024
const MAX_ATTACHMENT_MEDIA_TYPE_BYTES = 128
const MAX_ATTACHMENT_NAME_CHARS = 128
const MAX_NATIVE_ATTACHMENT_NAME_BYTES = 255
const ASK_USER_QUESTION_TOOL = 'ask_user_question'
const MAX_QUESTION_PROMPTS = 32
const MAX_QUESTION_PROMPT_TOTAL_BYTES = 32 * 1024
const MAX_QUESTION_ID_BYTES = 128
const MAX_QUESTION_TEXT_BYTES = 4 * 1024
const MAX_QUESTION_HEADER_BYTES = 256
const MAX_QUESTION_LABEL_BYTES = 256
const MAX_QUESTION_OPTIONS = 16
const MAX_LIVE_REVISIONS = 64
const MAX_TRACKED_INTERRUPTIONS = 64
const MAX_HOISTED_ATTEMPTS = 64

const CONTROL = /\p{Cc}/u
const MEDIA_TYPE = /^[A-Za-z0-9/+._-]+$/
// Unicode `White_Space` (Rust `char::is_whitespace` / `str::trim`).
const WHITESPACE = /[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]/

const isControl = character => CONTROL.test(character)
const isWhitespace = character => WHITESPACE.test(character)

const hasOwn = (value, key) => value !== null && typeof value === 'object'
  && Object.hasOwn(value, key)

function get(value, key) {
  return value !== null && typeof value === 'object' ? value[key] : undefined
}

/** Presence-based lookup: a JSON `null` member counts as present (Rust `.get`). */
function firstPresent(value, key) {
  if (!hasOwn(value, key)) return { present: false, value: undefined }
  return { present: true, value: value[key] }
}

function asString(value) {
  return typeof value === 'string' ? value : undefined
}

function asBool(value) {
  return typeof value === 'boolean' ? value : undefined
}

/** Rust `Value::as_u64`: non-negative JSON integers only. */
function asU64(value) {
  return Number.isSafeInteger(value) && value >= 0 ? value : undefined
}

/** Rust `Value::as_i64`: signed JSON integers only. */
function asI64(value) {
  return Number.isSafeInteger(value) ? value : undefined
}

/** Rust `u64 as u32`, which truncates modulo 2^32. */
function toU32(value) {
  const truncated = asU64(value)
  if (truncated === undefined) return 0
  return truncated >>> 0
}

function asU32(value) {
  const wide = asU64(value)
  return wide !== undefined && wide <= 0xffff_ffff ? wide : undefined
}

function trimWhitespace(value) {
  let start = 0
  let end = value.length
  while (start < end && isWhitespace(value[start])) start += 1
  while (end > start && isWhitespace(value[end - 1])) end -= 1
  return value.slice(start, end)
}

function trimEndWhitespace(value) {
  let end = value.length
  while (end > 0 && isWhitespace(value[end - 1])) end -= 1
  return value.slice(0, end)
}

const isBlank = value => trimWhitespace(value) === ''

function utf8Length(value) {
  if (typeof value !== 'string') return 0
  let bytes = 0
  for (const character of value) {
    const code = character.codePointAt(0)
    bytes += code <= 0x7f ? 1 : code <= 0x7ff ? 2 : code <= 0xffff ? 3 : 4
  }
  return bytes
}

/** Largest prefix of `text` whose UTF-8 encoding is at most `limit` bytes. */
function truncateUtf8(text, limit) {
  let bytes = 0
  let end = 0
  for (const character of text) {
    const code = character.codePointAt(0)
    const size = code <= 0x7f ? 1 : code <= 0x7ff ? 2 : code <= 0xffff ? 3 : 4
    if (bytes + size > limit) break
    bytes += size
    end += character.length
  }
  return text.slice(0, end)
}

/** Normalize a native journal record, or `null` when it is not deserializable. */
export function normalizeEvent(value) {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) return null
  const type = asString(value.type)
  if (type === undefined) return null
  let stamp
  if (hasOwn(value, 'time')) {
    stamp = asI64(value.time)
    if (stamp === undefined) return null
  } else if (hasOwn(value, 'createdAt')) {
    stamp = asI64(value.createdAt)
    if (stamp === undefined) return null
  } else {
    stamp = 0
  }
  let seq = 0
  if (hasOwn(value, 'seq')) {
    seq = asI64(value.seq)
    if (seq === undefined) return null
  }
  const data = hasOwn(value, 'data') ? value.data : null
  return { type, seq, time: stamp, data }
}

const authoredAt = event => Math.max(0, event.time)

function eventData(event) {
  return event.data === null || event.data === undefined ? null : event.data
}

// ---------------------------------------------------------------------------
// Content blocks
// ---------------------------------------------------------------------------

/** Join every `text` block; reasoning/images/files/tool calls are ignored. */
export function contentText(content) {
  if (!Array.isArray(content)) return ''
  let text = ''
  for (const block of content) {
    if (asString(get(block, 'type')) !== 'text') continue
    const value = asString(get(block, 'text'))
    if (value !== undefined) text += value
  }
  return text
}

function boundText(text, maxBytes, state) {
  if (maxBytes === null || maxBytes === undefined) return text
  if (utf8Length(text) <= maxBytes) return text
  state.truncated = true
  return truncateUtf8(text, maxBytes)
}

function safeMediaType(value) {
  if (value === '') return ''
  if (value.length > MAX_ATTACHMENT_MEDIA_TYPE_BYTES) return ''
  return MEDIA_TYPE.test(value) ? value : ''
}

/** Public display label: no path separators, no control chars, 128 chars. */
function safeAttachmentName(value) {
  if (value.includes('/') || value.includes('\\')) return ''
  let out = ''
  let count = 0
  for (const character of value) {
    if (isControl(character)) continue
    if (count >= MAX_ATTACHMENT_NAME_CHARS) break
    out += character
    count += 1
  }
  return trimWhitespace(out)
}

/** Stored leaf object name: 255 UTF-8 bytes, control characters dropped. */
function nativeAttachmentName(value) {
  let cleaned = ''
  for (const character of value) {
    if (!isControl(character)) cleaned += character
  }
  if (cleaned === '') return undefined
  return truncateUtf8(cleaned, MAX_NATIVE_ATTACHMENT_NAME_BYTES)
}

function attachmentBlock(block) {
  const kind = asString(get(block, 'type'))
  const nested = firstPresent(block, 'attachment')
  if (!nested.present && kind !== 'image' && kind !== 'file') return null
  const attachment = nested.present ? nested.value : block
  const id = asString(get(attachment, 'attachmentId')) ?? ''
  let mediaType = safeMediaType(asString(get(attachment, 'mediaType')) ?? '')
  if (mediaType === '' && kind === 'file') mediaType = 'application/octet-stream'
  const rawName = asString(get(attachment, 'name')) ?? ''
  const name = safeAttachmentName(rawName)
  const nativeName = nativeAttachmentName(rawName)
  const bytes = asU64(get(attachment, 'bytes'))
  let native = null
  if (id !== '') {
    native = { attachment_id: id, media_type: mediaType }
    const width = asU32(get(attachment, 'width'))
    const height = asU32(get(attachment, 'height'))
    if (width !== undefined) native.width = width
    if (height !== undefined) native.height = height
    if (bytes !== undefined) native.bytes = bytes
    if (nativeName !== undefined) native.name = nativeName
  }
  return {
    type: 'attachment',
    media_type: mediaType,
    name,
    size: bytes ?? 0,
    available: id !== '',
    native,
  }
}

function noticeBlock(category, state, summary) {
  const block = { type: 'notice', category, state }
  if (summary !== undefined) block.summary = summary
  return block
}

function toolActivityBlock(fields) {
  const block = {
    type: 'tool_activity',
    call_id: fields.call_id,
    name: fields.name,
  }
  if (fields.summary !== undefined) block.summary = fields.summary
  if (fields.progress !== undefined) block.progress = fields.progress
  if (fields.stages !== undefined && fields.stages.length > 0) block.stages = fields.stages
  if (fields.result !== undefined && fields.result.length > 0) block.result = fields.result
  block.outcome = fields.outcome
  if (fields.failure_code !== undefined) block.failure_code = fields.failure_code
  if (fields.questions !== undefined && fields.questions.length > 0) {
    block.questions = fields.questions
  }
  return block
}

const truncatedToolOutputNotice = () => noticeBlock(
  'unsupported_content',
  'completed',
  'Tool output truncated to the history page budget',
)

const contentTruncatedNotice = () => noticeBlock(
  'unsupported_content',
  'completed',
  'Content truncated to the history page budget',
)

const serializedBytes = value => Buffer.byteLength(JSON.stringify(value))

/**
 * JSON-encoded UTF-8 cost of one code point, excluding surrounding quotes.
 * Quotes, backslashes/control characters and lone surrogates expand under
 * `JSON.stringify`, so raw text length alone cannot bound the wire bytes.
 */
export function jsonEncodedCharBytes(character) {
  const code = character.codePointAt(0)
  if (code < 0x20) {
    return code === 0x08 || code === 0x09 || code === 0x0a || code === 0x0c || code === 0x0d
      ? 2
      : 6
  }
  if (code === 0x22 || code === 0x5c) return 2
  if (code > 0xffff) return 4
  if (code >= 0xd800 && code <= 0xdfff) return 6
  return code <= 0x7f ? 1 : code <= 0x7ff ? 2 : 3
}

/**
 * Bound the `text` fallback to `maxJsonBytes` JSON-encoded bytes including its
 * quotes. Normal content is returned verbatim; oversized content keeps its
 * leading prefix while `blocks` carries the authoritative truncated view.
 */
function boundedContentText(content, maxJsonBytes) {
  if (!Array.isArray(content) || maxJsonBytes < 2) return ''
  let text = ''
  let bytes = 2
  outer: for (const block of content) {
    if (asString(get(block, 'type')) !== 'text') continue
    const value = asString(get(block, 'text'))
    if (value === undefined) continue
    for (const character of value) {
      const cost = jsonEncodedCharBytes(character)
      if (bytes + cost > maxJsonBytes) break outer
      text += character
      bytes += cost
    }
  }
  return text
}

/**
 * Bound one display prompt field and strip control characters. The caller's
 * remaining prompt budget is consumed only for emitted bytes.
 */
function displayText(value, limit, budget) {
  const effective = Math.min(limit, budget.remaining)
  if (effective === 0) return undefined
  let out = ''
  let bytes = 0
  let started = false
  for (const raw of value) {
    const character = isControl(raw) ? ' ' : raw
    if (!started && isWhitespace(character)) continue
    started = true
    const size = utf8Length(character)
    if (bytes + size > effective) break
    out += character
    bytes += size
  }
  const trimmed = trimEndWhitespace(out)
  if (trimmed === '') return undefined
  budget.remaining -= utf8Length(trimmed)
  return trimmed
}

function questionPromptsFromToolCall(name, rawArgs) {
  // DSH exposes exactly one user-question tool. Matching arbitrary names by
  // substring would turn unrelated raw tool arguments into display content.
  if (name !== ASK_USER_QUESTION_TOOL) return []
  if (rawArgs === undefined || rawArgs === null) return []
  let object
  if (typeof rawArgs === 'string') {
    let parsed
    try {
      parsed = JSON.parse(rawArgs)
    } catch {
      return []
    }
    if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) return []
    object = parsed
  } else if (typeof rawArgs === 'object' && !Array.isArray(rawArgs)) {
    object = rawArgs
  } else {
    return []
  }
  const items = get(object, 'questions')
  if (!Array.isArray(items)) return []
  const budget = { remaining: MAX_QUESTION_PROMPT_TOTAL_BYTES }
  const prompts = []
  for (const item of items.slice(0, MAX_QUESTION_PROMPTS)) {
    const id = asString(get(item, 'id'))
    if (id === undefined) continue
    if (isBlank(id) || utf8Length(id) > MAX_QUESTION_ID_BYTES
      || id.split('').some(isControl) || utf8Length(id) > budget.remaining) continue
    budget.remaining -= utf8Length(id)
    const rawQuestion = asString(get(item, 'question'))
    if (rawQuestion === undefined) continue
    const question = displayText(rawQuestion, MAX_QUESTION_TEXT_BYTES, budget)
    if (question === undefined) continue
    const rawHeader = asString(get(item, 'header'))
    const header = rawHeader === undefined
      ? undefined
      : displayText(rawHeader, MAX_QUESTION_HEADER_BYTES, budget)
    const options = []
    const values = get(item, 'options')
    if (Array.isArray(values)) {
      for (const option of values.slice(0, MAX_QUESTION_OPTIONS)) {
        const labelled = get(option, 'label')
        const label = asString(labelled) ?? asString(option)
        if (label === undefined) continue
        const displayed = displayText(label, MAX_QUESTION_LABEL_BYTES, budget)
        if (displayed !== undefined) options.push(displayed)
      }
    }
    let multiSelect = false
    if (hasOwn(item, 'multiSelect')) {
      multiSelect = asBool(item.multiSelect) ?? false
    } else if (hasOwn(item, 'multi_select')) {
      multiSelect = asBool(item.multi_select) ?? false
    }
    const prompt = { id, question }
    if (header !== undefined) prompt.header = header
    if (options.length > 0) prompt.options = options
    prompt.multi_select = multiSelect
    prompts.push(prompt)
  }
  return prompts
}

function projectContentBlock(block, maxBytes, state) {
  const type = asString(get(block, 'type'))
  if (type === 'text' || type === 'reasoning') {
    const text = asString(get(block, 'text'))
    if (text === undefined) return null
    return { type, text: boundText(text, maxBytes, state) }
  }
  if (type === 'image' || type === 'file') {
    return attachmentBlock(block)
  }
  if (type === 'tool-call') {
    const callId = asString(get(block, 'id'))
    if (callId === undefined) return null
    const name = asString(get(block, 'name')) ?? 'Tool'
    const args = firstPresent(block, 'arguments')
    const rawArgs = args.present ? args.value : get(block, 'input')
    return toolActivityBlock({
      call_id: callId,
      name,
      summary: summarizeToolArguments(name, rawArgs),
      stages: ['preparation'],
      result: [],
      outcome: 'unspecified',
      questions: questionPromptsFromToolCall(name, rawArgs),
    })
  }
  const kind = type ?? 'unknown'
  return noticeBlock(
    'unsupported_content',
    'completed',
    `Unsupported content block: ${kind}`,
  )
}

/**
 * Decode source content into bounded history blocks.
 *
 * `maxBytes` bounds each text/reasoning block. When `totalBytes` is given the
 * serialized blocks array is bounded as a whole: blocks are added in source
 * order until the next one would exceed the budget (which reserves room for the
 * truncation notice), then decoding stops and the notice is appended. A `null`
 * `totalBytes` keeps complete queue snapshots untruncated.
 */
function decodeContentBlocks(content, maxBytes, totalBytes = null) {
  if (!Array.isArray(content)) return []
  const state = { truncated: false }
  const blocks = []
  let usedBytes = 0
  const notice = totalBytes === null ? null : contentTruncatedNotice()
  // `- 2` leaves room for the `text` fallback's JSON quotes; the notice block
  // plus its separating comma is reserved so appending it can never overflow.
  const available = totalBytes === null
    ? Number.POSITIVE_INFINITY
    : totalBytes - 2 - serializedBytes(notice) - 1
  for (const block of content) {
    const projected = projectContentBlock(block, maxBytes, state)
    if (projected === null) continue
    const cost = serializedBytes(projected)
    const separator = blocks.length > 0 ? 1 : 0
    if (totalBytes !== null && usedBytes + separator + cost > available) {
      // Stop adding blocks beyond the per-message budget; the appended notice
      // keeps the omission visible rather than silently cutting content.
      state.truncated = true
      break
    }
    blocks.push(projected)
    usedBytes += separator + cost
  }
  if (state.truncated) blocks.push(contentTruncatedNotice())
  return blocks
}

/** History-page content blocks: 128 KiB per text block and a bounded total. */
export function contentBlocks(content) {
  return decodeContentBlocks(content, HISTORY_CONTENT_BLOCK_BYTES, HISTORY_MESSAGE_CONTENT_BYTES)
}

/** Queue-read content blocks: complete snapshots are never truncated here. */
export function queueContentBlocks(content) {
  return decodeContentBlocks(content, null, null)
}

// ---------------------------------------------------------------------------
// Durable event projection (`project_one`)
// ---------------------------------------------------------------------------

function message({ id, role, authored, text, blocks, originAttempt, deliveryId }) {
  const projected = {
    message_id: id,
    role,
    authored_at_unix_ms: authored,
    text,
  }
  if (originAttempt !== undefined) projected.origin_attempt = originAttempt
  if (deliveryId !== undefined) projected.delivery_id = deliveryId
  if (blocks !== undefined && blocks.length > 0) projected.blocks = blocks
  return projected
}

function noticeMessage(event, category, state, summary, text = '') {
  return message({
    id: `notice-${event.seq}`,
    role: 'notice',
    authored: authoredAt(event),
    text,
    blocks: [noticeBlock(category, state, summary)],
  })
}

/**
 * Project one user/assistant content array within the per-message content
 * budget. `blocks` is authoritative; `text` is a bounded display fallback that
 * only keeps what fits beside the serialized blocks.
 */
function messageContent(content) {
  const blocks = contentBlocks(content)
  const blocksBytes = blocks.length > 0 ? serializedBytes(blocks) : 0
  const text = boundedContentText(content, Math.max(2, HISTORY_MESSAGE_CONTENT_BYTES - blocksBytes))
  return { text, blocks }
}

const nativeErrorPresent = data => firstPresent(data, 'error').present
  && data.error !== null

const assistantMessageInterrupted = data => firstPresent(data, 'interrupted').present
  && data.interrupted !== null

/** `turn/end.data.reason.kind` is the only turn-outcome authority. */
function turnEndCommitted(data) {
  const kind = asString(get(get(data, 'reason'), 'kind'))
  return kind === 'completed' || kind === 'max-tokens'
}

function projectOne(event) {
  const data = eventData(event)
  switch (event.type) {
    case 'user/message': {
      const sourceKind = (() => {
        const kind = asString(get(get(data, 'source'), 'kind'))
        return kind !== undefined && kind !== '' ? kind : undefined
      })()
      if (sourceKind === undefined) {
        return message({
          id: `context-${event.seq}`,
          role: 'notice',
          authored: authoredAt(event),
          text: '',
          blocks: [noticeBlock('omission', 'completed', 'Source context is unavailable')],
        })
      }
      if (sourceKind !== 'user') {
        const label = CONTEXT_LABEL.get(sourceKind)
        if (label === undefined) return null
        return message({
          id: `context-${event.seq}`,
          role: 'notice',
          authored: authoredAt(event),
          text: '',
          blocks: [noticeBlock('context', 'completed', label)],
        })
      }
      const nativeId = asString(get(data, 'id'))
      if (nativeId === undefined) return null
      const rpcId = asString(get(get(data, 'source'), 'rpcId'))
      const submissionId = rpcId !== undefined && rpcId !== '' ? rpcId : undefined
      const id = submissionId ?? nativeId
      if (!hasOwn(data, 'content')) return null
      const content = data.content
      const { text, blocks } = messageContent(content)
      if (isBlank(text) && blocks.length === 0) return null
      // DSH keeps the collapsed native identity but still reports the source
      // submission id so clients can reconcile their optimistic item.
      return message({
        id,
        role: 'user',
        authored: authoredAt(event),
        text,
        blocks,
        deliveryId: submissionId,
      })
    }
    case 'assistant/message': {
      const nativeMessage = get(data, 'message')
      const id = asString(get(nativeMessage, 'id'))
      if (id === undefined) return null
      if (!hasOwn(nativeMessage, 'content')) return null
      const content = nativeMessage.content
      const { text, blocks } = messageContent(content)
      const interrupted = assistantMessageInterrupted(data)
      if (isBlank(text) && blocks.length === 0 && !interrupted) return null
      return message({ id, role: 'assistant', authored: authoredAt(event), text, blocks })
    }
    case 'tool/result': {
      const nativeMessage = get(data, 'message')
      const source = get(nativeMessage, 'source')
      let callIdSlot = firstPresent(source, 'callId')
      if (!callIdSlot.present) callIdSlot = firstPresent(data, 'callId')
      if (!callIdSlot.present) callIdSlot = firstPresent(data, 'call_id')
      const resolvedCallId = callIdSlot.present ? asString(callIdSlot.value) : undefined
      if (resolvedCallId === undefined) return null
      const callId = resolvedCallId
      const failed = asBool(get(nativeMessage, 'isError')) === true
        || nativeErrorPresent(data)
      const rawContent = get(nativeMessage, 'content')
      const content = hasOwn(nativeMessage, 'content') ? contentText(rawContent) : ''
      const state = { truncated: false }
      const result = []
      if (content !== '') {
        result.push({ type: 'text', text: boundText(content, TOOL_RESULT_BYTES, state) })
      }
      // Images and files a tool returned belong to that tool's result, not
      // to the transcript. Keeping them inside the activity lets clients fold
      // process screenshots under the tool row instead of leaking each one
      // into the main timeline.
      if (Array.isArray(rawContent)) {
        for (const part of rawContent) {
          const attachment = attachmentBlock(part)
          if (attachment !== null) result.push(attachment)
        }
      }
      const blocks = [toolActivityBlock({
        call_id: callId,
        name: 'Tool',
        stages: ['settlement'],
        result,
        outcome: failed ? 'failed' : 'succeeded',
        failure_code: failed ? 'tool_error' : undefined,
        questions: [],
      })]
      if (state.truncated) blocks.push(truncatedToolOutputNotice())
      return message({
        id: `tool-${event.seq}`,
        role: 'tool',
        authored: authoredAt(event),
        text: '',
        blocks,
      })
    }
    case 'tool/ptc-dispatch-start':
    case 'tool/ptc-dispatch': {
      const callId = asString(get(data, 'subCallId'))
      if (callId === undefined || callId === '') return null
      const name = asString(get(data, 'name')) ?? 'Tool'
      const settlement = event.type === 'tool/ptc-dispatch'
      const failed = asBool(get(data, 'isError')) === true
      const state = { truncated: false }
      const result = []
      if (settlement) {
        const contentSlot = firstPresent(data, 'content')
        if (contentSlot.present) {
          const content = contentSlot.value
          const text = contentText(content)
          if (text !== '') {
            result.push({ type: 'text', text: boundText(text, TOOL_RESULT_BYTES, state) })
          }
          if (Array.isArray(content)) {
            for (const part of content) {
              const attachment = attachmentBlock(part)
              if (attachment !== null) result.push(attachment)
            }
          }
        }
      }
      const argsSlot = firstPresent(data, 'arguments')
      const rawArgs = argsSlot.present ? argsSlot.value : undefined
      const blocks = [toolActivityBlock({
        call_id: callId,
        name,
        summary: settlement ? undefined : summarizeToolArguments(name, rawArgs),
        stages: [settlement ? 'settlement' : 'execution'],
        result,
        outcome: settlement ? (failed ? 'failed' : 'succeeded') : 'unspecified',
        failure_code: failed ? 'tool_error' : undefined,
        questions: questionPromptsFromToolCall(name, rawArgs),
      })]
      if (state.truncated) blocks.push(truncatedToolOutputNotice())
      return message({
        id: `tool-ptc-${event.seq}`,
        role: 'tool',
        authored: authoredAt(event),
        text: '',
        blocks,
      })
    }
    case 'tool/call': {
      const callId = asString(get(data, 'callId'))
      if (callId === undefined) return null
      const name = asString(get(data, 'name')) ?? 'Tool'
      const argsSlot = firstPresent(data, 'arguments')
      const rawArgs = argsSlot.present ? argsSlot.value : get(data, 'input')
      return message({
        id: `tool-call-${event.seq}`,
        role: 'tool',
        authored: authoredAt(event),
        text: '',
        blocks: [toolActivityBlock({
          call_id: callId,
          name,
          summary: summarizeToolArguments(name, rawArgs),
          stages: ['preparation'],
          result: [],
          outcome: 'unspecified',
          questions: questionPromptsFromToolCall(name, rawArgs),
        })],
      })
    }
    case 'command/run':
    case 'command/done': {
      const name = asString(get(data, 'name')) ?? ''
      let category = 'command'
      let state
      let summary
      if (event.type === 'command/run') {
        state = 'started'
        summary = name === '' ? 'Command started' : `Command ${name} started`
      } else {
        const failed = asString(get(data, 'kind')) === 'error'
        state = failed ? 'failed' : 'completed'
        const action = failed ? 'failed' : 'completed'
        summary = name === '' ? `Command ${action}` : `Command ${name} ${action}`
      }
      return noticeMessage(event, category, state, summary)
    }
    case 'turn/end': {
      const kind = asString(get(get(data, 'reason'), 'kind'))
      switch (kind) {
        case 'max-tokens':
          return noticeMessage(event, 'max_output', 'reached', 'Output limit reached')
        case 'error':
          return noticeMessage(event, 'turn', 'failed', 'Turn failed', 'Turn failed')
        case 'blocked':
          return noticeMessage(event, 'turn', 'failed', 'Turn blocked', 'Turn blocked')
        case 'interrupted':
          return noticeMessage(event, 'turn', 'failed', 'Turn interrupted', 'Turn interrupted')
        case 'aborted':
          return noticeMessage(event, 'turn', 'cancelled', 'Turn cancelled', 'Turn cancelled')
        default:
          return null
      }
    }
    case 'llm/retry':
      return noticeMessage(
        event, 'retry', 'scheduled', 'Model request retry scheduled',
        'Model request retry scheduled',
      )
    case 'llm/retry-started':
      return noticeMessage(
        event, 'retry', 'started', 'Model request retry started',
        'Model request retry started',
      )
    case 'compaction/start':
      return noticeMessage(
        event, 'compaction', 'started', 'Compaction started', 'Compaction started',
      )
    case 'compaction/end':
      if (nativeErrorPresent(data)) {
        return noticeMessage(
          event, 'compaction', 'failed', 'Compaction failed', 'Compaction failed',
        )
      }
      return noticeMessage(
        event, 'compaction', 'completed', 'Compaction completed', 'Compaction completed',
      )
    default:
      return null
  }
}

// ---------------------------------------------------------------------------
// Retry state machine
// ---------------------------------------------------------------------------

/** @returns {{retries: Map<string, {turn: number|null, step: number|null}>}} */
export function createProjection() {
  return { retries: new Map() }
}

function compareCodePoints(left, right) {
  const a = left[Symbol.iterator]()
  const b = right[Symbol.iterator]()
  for (;;) {
    const nextA = a.next()
    const nextB = b.next()
    if (nextA.done || nextB.done) {
      if (nextA.done && nextB.done) return 0
      return nextA.done ? -1 : 1
    }
    const codeA = nextA.value.codePointAt(0)
    const codeB = nextB.value.codePointAt(0)
    if (codeA !== codeB) return codeA < codeB ? -1 : 1
  }
}

function advanceRetries(projection, event) {
  const data = eventData(event)
  switch (event.type) {
    case 'llm/retry': {
      const id = asString(get(data, 'retryId'))
      if (id !== undefined) {
        projection.retries.set(id, {
          turn: asU64(get(data, 'turn')) ?? null,
          step: asU64(get(data, 'step')) ?? null,
        })
      }
      return []
    }
    case 'llm/retry-started': {
      const id = asString(get(data, 'retryId'))
      if (id !== undefined) projection.retries.delete(id)
      return []
    }
    case 'step/end':
    case 'turn/end': {
      const turn = asU64(get(data, 'turn')) ?? null
      const step = asU64(get(data, 'step')) ?? null
      const cancelled = []
      for (const [id, retry] of projection.retries) {
        if (retry.turn !== turn) continue
        if (event.type !== 'turn/end' && retry.step !== step) continue
        cancelled.push(id)
      }
      cancelled.sort(compareCodePoints)
      for (const id of cancelled) projection.retries.delete(id)
      return cancelled
    }
    default:
      return []
  }
}

/** Only these durable events feed paged-read retry seeding. */
export function isRetryLifecycleEvent(event) {
  const normalized = normalizeEvent(event)
  if (normalized === null) return false
  return normalized.type === 'llm/retry' || normalized.type === 'llm/retry-started'
    || normalized.type === 'step/end' || normalized.type === 'turn/end'
}

/** Advance retry state without emitting messages (paged-read seeding). */
export function observeEvent(projection, event) {
  const normalized = normalizeEvent(event)
  if (normalized === null) return
  advanceRetries(projection, normalized)
}

/**
 * Project one durable event into zero or more normalized messages: the
 * per-event message first, then one cancellation notice per retry the event
 * settled (sorted by retry id).
 */
export function projectMessages(projection, event) {
  const normalized = normalizeEvent(event)
  if (normalized === null) return []
  const messages = []
  const projected = projectOne(normalized)
  if (projected !== null) messages.push(projected)
  for (const id of advanceRetries(projection, normalized)) {
    messages.push({
      message_id: `notice-retry-cancelled-${normalized.seq}-${id}`,
      role: 'notice',
      authored_at_unix_ms: authoredAt(normalized),
      text: '',
      blocks: [noticeBlock('retry', 'cancelled', 'Model request retry cancelled')],
    })
  }
  return messages
}

// ---------------------------------------------------------------------------
// Live frames and baseline replay
// ---------------------------------------------------------------------------

/**
 * Normalize one native assistant-stream `start`/`chunk` frame.
 * @returns {{attempt: string, update: object}|null}
 */
export function liveFromNativeFrame(frame) {
  const attempt = asString(get(frame, 'attemptId'))
  if (attempt === undefined) return null
  const type = asString(get(frame, 'type'))
  if (type === 'start') {
    return {
      attempt,
      update: {
        kind: 'started',
        turn: toU32(get(frame, 'turn')),
        step: toU32(get(frame, 'step')),
      },
    }
  }
  if (type !== 'chunk') return null
  const chunk = get(frame, 'chunk')
  if (chunk === null || chunk === undefined) return null
  const index = asU64(get(chunk, 'index')) ?? asU64(get(frame, 'index')) ?? 0
  const chunkType = asString(get(chunk, 'type'))
  if (chunkType === 'text-delta' || chunkType === 'reasoning-delta') {
    const text = asString(get(chunk, 'text'))
    if (text === undefined) return null
    const kind = chunkType === 'text-delta' ? 'text' : 'reasoning'
    return { attempt, update: { block_id: `${kind}-${index}`, kind, text } }
  }
  if (chunkType !== 'block-end') return null
  const block = get(chunk, 'block')
  if (block === null || block === undefined) return null
  const blockType = asString(get(block, 'type'))
  if (blockType !== 'text' && blockType !== 'reasoning') return null
  const text = asString(get(block, 'text'))
  if (text === undefined) return null
  return {
    attempt,
    update: { replace: true, block_id: `${blockType}-${index}`, kind: blockType, text },
  }
}

/**
 * Rebuild the provisional attempt carried by a follow-opening baseline.
 * @returns {{attempt: string, revision: number, updates: object[]}|null}
 */
export function liveFromNativeBaseline(baseline) {
  const activeAttempt = get(baseline, 'activeAttempt')
  if (activeAttempt === null || activeAttempt === undefined) return null
  const attempt = asString(get(activeAttempt, 'attemptId'))
  if (attempt === undefined || attempt === '') return null
  const revision = asI64(get(baseline, 'revision')) ?? 0
  const nextIndex = asU64(get(activeAttempt, 'nextIndex'))
  const updates = [{
    kind: 'started',
    turn: toU32(get(activeAttempt, 'turn')),
    step: toU32(get(activeAttempt, 'step')),
  }]
  const stream = get(activeAttempt, 'stream')
  if (!Array.isArray(stream)) return { attempt, revision, updates }
  let replayed = 0
  for (const record of stream) {
    const recordType = asString(get(record, 'type'))
    if (recordType === 'chunk') {
      if (nextIndex !== undefined && replayed >= nextIndex) break
      const converted = liveFromNativeFrame({
        type: 'chunk',
        attemptId: attempt,
        chunk: get(record, 'chunk'),
      })
      if (converted !== null) updates.push(converted.update)
      replayed += 1
      continue
    }
    if (recordType === 'text-chunks' || recordType === 'reasoning-chunks') {
      const kind = recordType === 'text-chunks' ? 'text' : 'reasoning'
      const blockId = `${kind}-${asU64(get(record, 'index')) ?? 0}`
      const texts = get(record, 'texts')
      if (!Array.isArray(texts)) continue
      for (const text of texts) {
        if (nextIndex !== undefined && replayed >= nextIndex) break
        if (typeof text === 'string') {
          updates.push({ block_id: blockId, kind, text })
        }
        replayed += 1
      }
      continue
    }
    if (recordType === 'tool-call-chunks') {
      // Tool activity has no provisional projection; its chunks still count
      // toward `nextIndex`, which indexes the complete stream.
      const args = get(record, 'args')
      replayed += Array.isArray(args) ? args.length : 0
    }
  }
  return { attempt, revision, updates }
}

/**
 * Classify a native `assistant-stream` `end` frame.
 * @returns {{kind: 'message'|'attempt'|'abandoned'|'unknown', seq?: number}|null}
 */
export function attemptEnd(frame) {
  if (asString(get(frame, 'type')) !== 'end') return null
  const attempt = asString(get(frame, 'attemptId'))
  if (attempt === undefined || attempt === '') return null
  const outcome = get(frame, 'outcome')
  const kind = asString(get(outcome, 'kind'))
  if (kind === 'abandoned') return { kind: 'abandoned' }
  if (kind !== 'committed') return { kind: 'unknown' }
  const eventType = asString(get(outcome, 'eventType'))
  if (eventType === 'assistant/message') {
    return { kind: 'message', seq: asI64(get(outcome, 'seq')) }
  }
  if (eventType === 'assistant/attempt') return { kind: 'attempt' }
  return { kind: 'unknown' }
}

export { assistantMessageInterrupted, turnEndCommitted }

// ---------------------------------------------------------------------------
// Watch state
// ---------------------------------------------------------------------------

function createTurnTracking() {
  return {
    open: false,
    lastAttempt: undefined,
    interruptedAttempts: [],
    interruptedSeqs: [],
  }
}

function turnBegin(turn) {
  turn.open = true
  turn.lastAttempt = undefined
}

function turnNoteAttempt(turn, attempt) {
  turn.lastAttempt = attempt
}

function turnNoteInterrupted(turn, attempt, seq) {
  if (attempt !== undefined && !turn.interruptedAttempts.includes(attempt)) {
    turn.interruptedAttempts.push(attempt)
    while (turn.interruptedAttempts.length > MAX_TRACKED_INTERRUPTIONS) {
      turn.interruptedAttempts.shift()
    }
  }
  if (!turn.interruptedSeqs.includes(seq)) {
    turn.interruptedSeqs.push(seq)
    while (turn.interruptedSeqs.length > MAX_TRACKED_INTERRUPTIONS) {
      turn.interruptedSeqs.shift()
    }
  }
}

function turnSettlementWasInterrupted(turn, attempt, seq) {
  return turn.interruptedAttempts.includes(attempt)
    || (seq !== undefined && turn.interruptedSeqs.includes(seq))
}

/** Close the observed turn and return the attempt that owns its outcome. */
function turnEnd(turn) {
  turn.open = false
  const attempt = turn.lastAttempt
  turn.lastAttempt = undefined
  return attempt
}

function turnLoseContext(turn) {
  turn.open = false
  turn.lastAttempt = undefined
}

function turnReset(turn) {
  const fresh = createTurnTracking()
  turn.open = fresh.open
  turn.lastAttempt = fresh.lastAttempt
  turn.interruptedAttempts = fresh.interruptedAttempts
  turn.interruptedSeqs = fresh.interruptedSeqs
}

/** Synthetic attempt identity for a turn whose assistant attempt was never seen. */
function turnEndAttempt(event) {
  const turn = asU64(get(eventData(event), 'turn'))
  return turn !== undefined ? `turn:${turn}` : `turn-end:${event.seq}`
}

/**
 * Create the mutable per-watch projector state.
 *
 * `{watchId, sessionId}` may be stored here or supplied per call; per-call
 * context overrides the stored ids.
 */
export function createWatchState(context = {}) {
  return {
    watchId: context.watchId,
    sessionId: context.sessionId,
    projection: createProjection(),
    historyHead: undefined,
    liveRevisions: new Map(),
    turn: createTurnTracking(),
    // Settlement hoist (70 ms durable assistant/message ↔ stream end join).
    attempts: new Set(),
    settlement: undefined,
    get settlementPending() {
      return this.settlement !== undefined
    },
  }
}

function watchContext(state, context) {
  return {
    watchId: context?.watchId ?? state.watchId,
    sessionId: context?.sessionId ?? state.sessionId,
  }
}

const cursorFor = seq => `seq:${seq}`

function liveNotification(context, attempt, update) {
  const params = {
    watch_id: context.watchId,
    session_id: context.sessionId,
    attempt,
  }
  if (update.kind === 'started') {
    params.turn = update.turn
    params.step = update.step
    return { method: 'live.started', params }
  }
  params.block_id = update.block_id
  params.kind = update.kind
  params.text = update.text
  return {
    method: update.replace === true ? 'live.reset' : 'live.delta',
    params,
  }
}

function endedNotification(context, attempt, committed, committedSeq) {
  const params = {
    watch_id: context.watchId,
    session_id: context.sessionId,
    attempt,
    committed,
  }
  if (committedSeq !== undefined && committedSeq !== null) params.committed_seq = committedSeq
  return { method: 'live.ended', params }
}

function historyBatch(context, cursor, from, messages) {
  const params = {
    watch_id: context.watchId,
    session_id: context.sessionId,
    cursor,
  }
  if (from !== undefined && from !== null) params.from = from
  params.messages = messages
  return { method: 'history.batch', params }
}

const historyReset = (context, reason) => ({
  method: 'history.reset',
  params: {
    watch_id: context.watchId,
    session_id: context.sessionId,
    reason,
  },
})

const runPhase = (context, running) => ({
  method: 'run_phase',
  params: {
    watch_id: context.watchId,
    session_id: context.sessionId,
    running,
  },
})

/**
 * Reset every piece of per-watch projection state (retry map, history head,
 * revision gate, turn tracking, settlement hoist) without emitting anything.
 * Used by the bridge for transport-level gaps before it emits `session.gap`.
 */
export function resetWatchState(state) {
  state.projection = createProjection()
  state.historyHead = undefined
  state.liveRevisions.clear()
  turnLoseContext(state.turn)
  state.attempts.clear()
  state.settlement = undefined
}

function rememberLiveRevision(state, attempt, revision) {
  if (state.liveRevisions.size >= MAX_LIVE_REVISIONS && !state.liveRevisions.has(attempt)) {
    state.liveRevisions.clear()
  }
  state.liveRevisions.set(attempt, revision)
}

/** Apply one durable watch event (already un-hoisted). */
function projectEventFrame(state, frame, context, out) {
  const event = normalizeEvent(get(frame, 'event'))
  if (event === null) {
    out.push(historyReset(context, 'invalid-native-watch-event'))
    return
  }
  const rawAttempt = asString(get(frame, 'attempt_id'))
  const attempt = rawAttempt !== undefined && rawAttempt !== ''
    ? rawAttempt
    : undefined
  const interrupted = event.type === 'assistant/message'
    && assistantMessageInterrupted(eventData(event))
  const messages = projectMessages(state.projection, event)
  if (event.type === 'assistant/message') {
    if (attempt !== undefined) turnNoteAttempt(state.turn, attempt)
    if (interrupted) {
      turnNoteInterrupted(state.turn, attempt, event.seq)
      if (state.turn.open) {
        const owner = attempt ?? state.turn.lastAttempt
        if (owner !== undefined) {
          // Report the failed attempt settlement before the partial message so
          // clients cannot read the committed message as a completed turn.
          out.push(endedNotification(context, owner, false))
        }
      }
    } else if (attempt !== undefined) {
      for (const projected of messages) {
        if (projected.role === 'assistant') projected.origin_attempt = attempt
      }
    }
  }
  if (messages.length > 0) {
    const cursor = cursorFor(event.seq)
    const from = state.historyHead
    state.historyHead = cursor
    out.push(historyBatch(context, cursor, from, messages))
  }
  switch (event.type) {
    case 'turn/start':
      turnBegin(state.turn)
      out.push(runPhase(context, true))
      break
    case 'turn/end':
    case 'session/interrupted': {
      const committed = turnEndCommitted(eventData(event))
      const owner = turnEnd(state.turn) ?? turnEndAttempt(event)
      out.push(endedNotification(context, owner, committed))
      out.push(runPhase(context, false))
      break
    }
    default:
      break
  }
}

function settlementMatchesEnd(state, streamFrame, settlementFrame) {
  if (asString(get(streamFrame, 'type')) !== 'end') return false
  const attempt = asString(get(streamFrame, 'attemptId'))
  if (attempt === undefined) return false
  const outcome = get(streamFrame, 'outcome')
  if (asString(get(outcome, 'kind')) !== 'committed') return false
  if (asString(get(outcome, 'eventType')) !== 'assistant/message') return false
  const event = normalizeEvent(get(settlementFrame, 'event'))
  if (event === null) return false
  if (asI64(get(outcome, 'seq')) !== event.seq) return false
  return state.attempts.has(attempt)
}

/** Emit the held settlement, optionally annotated with its attempt id. */
function flushSettlement(state, attemptId, context, out) {
  const frame = state.settlement
  if (frame === undefined) return
  state.settlement = undefined
  const flushed = attemptId === undefined ? frame : { ...frame, attempt_id: attemptId }
  projectEventFrame(state, flushed, context, out)
}

function processAssistantStream(state, frame, context, out) {
  if (frame === null || frame === undefined || typeof frame !== 'object') return
  const attempt = asString(get(frame, 'attemptId'))
  if (attempt === undefined || attempt === '') return
  const revision = asI64(get(frame, 'revision')) ?? 0
  const seen = state.liveRevisions.get(attempt)
  if (seen !== undefined && seen >= revision) return
  if (asString(get(frame, 'type')) === 'end') {
    rememberLiveRevision(state, attempt, revision)
    turnNoteAttempt(state.turn, attempt)
    const end = attemptEnd(frame)
    if (end === null || !state.turn.open) return
    if (end.kind === 'message') {
      if (turnSettlementWasInterrupted(state.turn, attempt, end.seq)) return
      out.push(endedNotification(context, attempt, true, end.seq))
      return
    }
    if (end.kind === 'abandoned') {
      out.push(endedNotification(context, attempt, false))
    }
    // `attempt`/`unknown` settlements defer to the authoritative turn boundary.
    return
  }
  const converted = liveFromNativeFrame(frame)
  if (converted === null) return
  rememberLiveRevision(state, attempt, revision)
  if (asString(get(frame, 'type')) === 'start') turnBegin(state.turn)
  turnNoteAttempt(state.turn, attempt)
  out.push(liveNotification(context, attempt, converted.update))
}

/**
 * Project the native follow-opening snapshot.
 *
 * Emits `history.batch` first (records are normally stripped by the plugin, so
 * it establishes the source cursor), then the baseline `live.started` and
 * replayed block updates.
 */
export function projectWatchSnapshot(state, snapshot, context) {
  const resolved = watchContext(state, context)
  const out = []
  // A held durable settlement must not be dropped by a fresh baseline.
  flushSettlement(state, undefined, resolved, out)
  const cursor = asI64(get(snapshot, 'cursor'))
  if (cursor === undefined) {
    out.push(historyReset(resolved, 'invalid-native-watch-snapshot'))
    return out
  }
  turnReset(state.turn)
  const messages = []
  const records = get(snapshot, 'records')
  if (Array.isArray(records)) {
    for (const record of records) {
      const event = normalizeEvent(get(record, 'event'))
      if (event === null) continue
      messages.push(...projectMessages(state.projection, event))
    }
  }
  const cursorValue = cursorFor(cursor)
  state.historyHead = cursorValue
  out.push(historyBatch(resolved, cursorValue, undefined, messages))
  const baseline = get(snapshot, 'assistantStream')
  if (baseline !== undefined && baseline !== null) {
    const replay = liveFromNativeBaseline(baseline)
    if (replay !== null) {
      // Insert before emitting so overlapping frames are dropped.
      state.liveRevisions.set(replay.attempt, replay.revision)
      if (state.attempts.size >= MAX_HOISTED_ATTEMPTS) state.attempts.clear()
      state.attempts.add(replay.attempt)
      turnBegin(state.turn)
      turnNoteAttempt(state.turn, replay.attempt)
      for (const update of replay.updates) {
        out.push(liveNotification(resolved, replay.attempt, update))
      }
    }
  }
  return out
}

/**
 * Project one native watch frame into RFC v1 notifications.
 *
 * Accepted native frames:
 * - `{type:'event', attempt_id?, event}`
 * - `{type:'assistant-stream', frame}`
 *
 * Extensions used by the watch bridge:
 * - `{type:'flush'}` — flush the 70 ms held settlement un-annotated.
 * - `{type:'gap', reason}` — reset projection state and emit `history.reset`.
 */
export function projectWatchFrame(state, frame, context) {
  const resolved = watchContext(state, context)
  const out = []
  if (frame === null || frame === undefined || typeof frame !== 'object') return out
  const type = asString(get(frame, 'type'))
  if (type === 'flush') {
    flushSettlement(state, undefined, resolved, out)
    return out
  }
  if (type === 'gap') {
    // A held committed message is still history; emit it before resyncing.
    flushSettlement(state, undefined, resolved, out)
    resetWatchState(state)
    out.push(historyReset(resolved, asString(get(frame, 'reason')) ?? 'app-server-watch-gap'))
    return out
  }
  if (type !== 'event' && type !== 'assistant-stream') return out
  const streamFrame = type === 'assistant-stream' ? get(frame, 'frame') : undefined
  if (state.settlement !== undefined) {
    const attempt = settlementMatchesEnd(state, streamFrame, state.settlement)
      ? asString(get(streamFrame, 'attemptId'))
      : undefined
    flushSettlement(state, attempt, resolved, out)
  }
  if (type === 'assistant-stream') {
    // Track attempt ids for the settlement hoist before the revision gate,
    // exactly like the native frame forwarder.
    const streamType = asString(get(streamFrame, 'type'))
    const streamAttempt = asString(get(streamFrame, 'attemptId'))
    if (streamAttempt !== undefined && streamType === 'chunk') {
      if (state.attempts.size >= MAX_HOISTED_ATTEMPTS) state.attempts.clear()
      state.attempts.add(streamAttempt)
    } else if (streamAttempt !== undefined && streamType === 'end') {
      state.attempts.delete(streamAttempt)
    }
    processAssistantStream(state, streamFrame, resolved, out)
    return out
  }
  const event = normalizeEvent(get(frame, 'event'))
  if (event !== null && event.type === 'assistant/message' && state.attempts.size > 0
    && asString(get(frame, 'attempt_id')) === undefined) {
    // DSH emits the durable message after the stream chunks; hold it briefly
    // so the matching committed stream end can annotate its attempt.
    state.settlement = frame
    return out
  }
  projectEventFrame(state, frame, resolved, out)
  return out
}

// ---------------------------------------------------------------------------
// Reply correlation (`session.message_reply`)
// ---------------------------------------------------------------------------

function replyEventFromWire(event) {
  const normalized = normalizeEvent(event)
  if (normalized === null) return null
  const data = eventData(normalized)
  if (normalized.type === 'user/message') {
    if (asString(get(get(data, 'source'), 'kind')) !== 'user') return null
    return { kind: 'user', id: asString(get(get(data, 'source'), 'rpcId')) }
  }
  if (normalized.type === 'assistant/message') {
    const projected = projectOne(normalized)
    return { kind: 'assistant', id: projected === null ? undefined : projected.message_id, seq: normalized.seq }
  }
  if (normalized.type === 'turn/end' || normalized.type === 'session/interrupted') {
    return { kind: 'turn-end' }
  }
  return null
}

/**
 * True when a durable event is the exact submitted user prompt. Paging
 * callers use this to stop walking older history as soon as the submission
 * page is reached.
 */
export function replySubmissionMatches(event, submitted) {
  const projected = replyEventFromWire(event)
  return projected !== null && projected.kind === 'user' && projected.id === submitted
}

function scanReply(events, submitted) {
  let submissionSeen = false
  let latest = null
  let settled = null
  for (const event of events) {
    if (event.kind === 'user' && event.id !== undefined && event.id === submitted) {
      if (submissionSeen) return { state: 'settled', evidence: { state: 'uncertain' } }
      submissionSeen = true
      continue
    }
    if (!submissionSeen || settled !== null) continue
    if (event.kind === 'assistant') {
      latest = event.id === undefined ? null : { id: event.id, seq: event.seq }
      continue
    }
    if (event.kind === 'turn-end') {
      settled = latest === null
        ? { state: 'uncertain' }
        : {
          state: 'committed',
          message_id: latest.id,
          source_locator: `dsh:seq:${latest.seq}`,
          projection_id: REPLY_PROJECTION_ID,
        }
      continue
    }
    if (event.kind === 'user') settled = { state: 'uncertain' }
  }
  if (settled !== null) return { state: 'settled', evidence: settled }
  if (submissionSeen) return { state: 'awaiting' }
  return { state: 'unobserved' }
}

function replyObservation(scan, observation) {
  if (scan.state === 'settled') return scan.evidence
  if (observation === undefined || observation === null) return { state: 'pending' }
  const pending = Array.isArray(observation.pendingInput) ? observation.pendingInput : []
  // A durable inbox admission listed in the native queue by the exact
  // submission id is exact evidence that the source observed the submission
  // and has not committed it yet, even before a `user/message` exists. The
  // queue occurrence is removed when the prompt is claimed or withdrawn.
  if (scan.state === 'unobserved' && observation.queued === true) {
    return pending.length > 0
      ? { state: 'input_required', kinds: [...pending] }
      : { state: 'pending' }
  }
  if (observation.running !== true) return { state: 'uncertain' }
  // `pending` means the source observed this submission and it has not
  // committed yet. An id we have not observed is not pending, even while the
  // session runs: the evidence cannot bind it to an open turn.
  if (scan.state !== 'awaiting') return { state: 'uncertain' }
  if (pending.length > 0) {
    return { state: 'input_required', kinds: [...pending] }
  }
  return { state: 'pending' }
}

/**
 * Stream a paged history scan and correlate one submitted prompt.
 *
 * `evidence(submitted, observation)` returns the `session.message_reply`
 * evidence; `observation` is `{running, pendingInput}` from the native state
 * (omit it to receive `pending` for an unsettled submission).
 */
export function createReplyScanner() {
  const events = []
  return {
    observe(event) {
      const projected = replyEventFromWire(event)
      if (projected !== null) events.push(projected)
    },
    evidence(submitted, observation) {
      return replyObservation(scanReply(events, submitted), observation)
    },
  }
}

/**
 * Correlate a submitted prompt against native durable events ordered
 * oldest→newest.
 *
 * Without `observation` the evidence is `committed`, `uncertain` (settled but
 * ambiguous) or `pending` (unsettled / unobserved). With
 * `observation = {running, pendingInput, queued}` it returns `pending` for an
 * observed, unsettled submission in a running session or for an unobserved id
 * whose exact submission occurrence is still admitted in the native queue,
 * `uncertain` for a stopped session or an unobserved id without queue
 * evidence, and `input_required` when actionable pending input blocks the
 * observed submission.
 */
export function replyEvidence(events, submitted, observation) {
  const scanner = createReplyScanner()
  for (const event of events) scanner.observe(event)
  return scanner.evidence(submitted, observation)
}

export { REPLY_PROJECTION_ID }
