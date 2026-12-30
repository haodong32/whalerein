/**
 * Pure normalization from OpenCode runtime payloads to RFC v1 records.
 *
 * No I/O, no state: every function maps a native object (or a small tuple of
 * them) onto the section 8 shape. Native names, payload JSON and display
 * heuristics never cross the socket; source context and raw tool arguments are
 * dropped rather than surfaced as conversation text.
 */

import {
  DEFAULT_HISTORY_LIMIT, MODEL_EFFECT_SCOPE, PERMISSION_TTL_MS,
} from './constants.js'

const CONTROL = /[\u0000-\u0008\u000B\u000C\u000E-\u001F\u007F]+/g
const MEDIA_TYPE = /^[a-z0-9][a-z0-9!#$&^_.+-]*\/[a-z0-9][a-z0-9!#$&^_.+-]*$/
const MAX_NAME = 256
const MAX_TOOL_SUMMARY = 200
const MAX_REASON = 512

function clampTimestamp(value) {
  return Number.isFinite(value) && value >= 0 ? Math.trunc(value) : 0
}

function stringValue(value) {
  return typeof value === 'string' ? value : ''
}

/** Strip control characters, collapse whitespace and bound a display string. */
export function displayText(value, limit) {
  const cleaned = stringValue(value).replace(CONTROL, ' ').replace(/\s+/g, ' ').trim()
  return limit === undefined ? cleaned : cleaned.slice(0, limit)
}

/** Display-safe file name: no path separators, no control characters. */
export function sanitizeName(value, fallback) {
  const raw = stringValue(value).replace(/[\\/]+$/, '')
  const base = raw.split(/[\\/]/).pop() ?? ''
  const cleaned = displayText(base, MAX_NAME)
  return cleaned.length > 0 ? cleaned : fallback
}

function mediaTypeOf(value) {
  const mime = stringValue(value).trim().toLowerCase()
  return MEDIA_TYPE.test(mime) ? mime : 'application/octet-stream'
}

/**
 * An attachment block/content for a native file part. OpenCode 1.19.6 has no
 * pull API, so the metadata renders but the bytes are not reachable:
 * `available:false` and `native:null` are the honest projection.
 */
export function attachmentContent(part) {
  return {
    media_type: mediaTypeOf(part?.mime),
    name: sanitizeName(part?.filename ?? part?.url, 'attachment'),
    size: 0,
    available: false,
    native: null,
  }
}

function attachmentBlock(part) {
  return { type: 'attachment', ...attachmentContent(part) }
}

/**
 * Map a native tool part onto an RFC `ToolActivity` block. Stages track the
 * native state; a running tool is preparation+execution, a settled one carries
 * its result text (or the native error string) and the settlement stage.
 */
export function toolActivity(part) {
  const state = part?.state ?? {}
  const status = state.status
  const activity = {
    type: 'tool_activity',
    call_id: displayText(part?.callID, MAX_NAME),
    name: displayText(part?.tool, MAX_NAME) || 'tool',
    outcome: 'unspecified',
  }
  const summary = displayText(state.title, MAX_TOOL_SUMMARY)
  if (summary.length > 0) activity.summary = summary
  if (status === 'completed') {
    activity.stages = ['preparation', 'execution', 'settlement']
    activity.outcome = 'succeeded'
    const result = []
    if (typeof state.output === 'string' && state.output.length > 0) result.push({ type: 'text', text: state.output })
    if (Array.isArray(state.attachments)) {
      for (const attachment of state.attachments) {
        if (attachment?.type === 'file') result.push({ type: 'attachment', ...attachmentContent(attachment) })
      }
    }
    if (result.length > 0) activity.result = result
  } else if (status === 'error') {
    activity.stages = ['preparation', 'execution', 'settlement']
    activity.outcome = 'failed'
    activity.failure_code = 'tool_error'
    if (typeof state.error === 'string' && state.error.length > 0) {
      activity.result = [{ type: 'text', text: state.error }]
    }
  } else if (status === 'running') {
    activity.stages = ['preparation', 'execution']
  } else {
    activity.stages = ['preparation']
  }
  return activity
}

const NOTICES = Object.freeze({
  retry: { category: 'retry', state: 'scheduled', summary: 'Model request retry scheduled' },
  compaction: { category: 'compaction', state: 'completed' },
})

/**
 * Project one native part onto a history block, or `null` when the part is
 * internal plumbing, synthetic context or otherwise not display content.
 */
export function blockFromPart(part) {
  if (!part || typeof part !== 'object') return null
  switch (part.type) {
    case 'text': {
      if (part.synthetic === true || part.ignored === true) return null
      const text = stringValue(part.text)
      return text.length > 0 ? { type: 'text', text } : null
    }
    case 'reasoning': {
      const text = stringValue(part.text)
      return text.length > 0 ? { type: 'reasoning', text } : null
    }
    case 'tool':
      return toolActivity(part)
    case 'file':
      return attachmentBlock(part)
    case 'retry':
      return { type: 'notice', ...NOTICES.retry }
    case 'compaction':
      return { type: 'notice', ...NOTICES.compaction }
    default:
      // step-start/step-finish/snapshot/patch/agent/subtask and unknown parts are
      // internal plumbing with no normalized equivalent.
      return null
  }
}

function textOfBlocks(blocks) {
  return blocks
    .filter(block => block.type === 'text')
    .map(block => block.text)
    .join('\n')
}

/**
 * Normalize one committed OpenCode message (`{info, parts}`) into an RFC
 * `Message`. User messages carry the native id as both identity and delivery
 * id; assistant messages carry it as the origin attempt.
 */
export function normalizeMessage(row) {
  const info = row?.info
  if (!info || typeof info !== 'object') return null
  const parts = Array.isArray(row.parts) ? row.parts : []
  const blocks = []
  for (const part of parts) {
    const block = blockFromPart(part)
    if (block) blocks.push(block)
  }
  const id = stringValue(info.id)
  const authored = clampTimestamp(info.time?.created)
  if (info.role === 'user') {
    return {
      message_id: id,
      role: 'user',
      authored_at_unix_ms: authored,
      text: textOfBlocks(blocks),
      delivery_id: id,
      ...(blocks.length > 0 ? { blocks } : {}),
    }
  }
  if (info.role === 'assistant') {
    return {
      message_id: id,
      role: 'assistant',
      authored_at_unix_ms: authored,
      text: textOfBlocks(blocks),
      origin_attempt: id,
      ...(blocks.length > 0 ? { blocks } : {}),
    }
  }
  return {
    message_id: id,
    role: 'notice',
    authored_at_unix_ms: authored,
    text: '',
    blocks: [{ type: 'notice', category: 'unsupported_content', state: 'completed' }],
  }
}

/** Normalize one native session into an RFC `SessionSummary`. */
export function normalizeSessionSummary(session, { directory, running, needsConfirmation } = {}) {
  return {
    session_id: stringValue(session?.id),
    title: stringValue(session?.title),
    ...(typeof directory === 'string' && directory.length > 0 ? { cwd: directory } : {}),
    updated_at_unix_ms: clampTimestamp(session?.time?.updated),
    running: running === true,
    queued_prompts: 0,
    archived: false,
    needs_confirmation: needsConfirmation === true,
  }
}

function defaultSelection(payload) {
  const defaults = payload?.default
  if (!defaults || typeof defaults !== 'object' || Array.isArray(defaults)) return null
  for (const [provider, model] of Object.entries(defaults)) {
    if (typeof provider === 'string' && provider.length > 0 && typeof model === 'string' && model.length > 0) {
      return { provider, model }
    }
  }
  return null
}

/**
 * Normalize `config.providers` onto the RFC `model.list` result. OpenCode
 * exposes only a boolean reasoning capability, so models carry no `reasoning`
 * effort catalog and the plugin never invents one.
 */
export function normalizeModelCatalog(payload) {
  const providers = Array.isArray(payload?.providers) ? payload.providers : []
  const groups = []
  for (const provider of providers) {
    const id = stringValue(provider?.id)
    if (id.length === 0) continue
    const models = []
    const entries = provider?.models && typeof provider.models === 'object' ? Object.entries(provider.models) : []
    for (const [key, model] of entries) {
      const modelId = stringValue(model?.id) || key
      if (typeof modelId !== 'string' || modelId.length === 0) continue
      models.push({ id: modelId, name: stringValue(model?.name) || modelId })
    }
    if (models.length === 0) continue
    groups.push({ id, name: stringValue(provider?.name) || id, models })
  }
  return {
    groups,
    default_selection: defaultSelection(payload),
    failures: [],
    effect_scope: MODEL_EFFECT_SCOPE,
    complete: true,
  }
}

function approvalReason(payload) {
  const patterns = Array.isArray(payload?.patterns)
    ? payload.patterns.filter(pattern => typeof pattern === 'string' && pattern.length > 0)
    : typeof payload?.patterns === 'string' && payload.patterns.length > 0 ? [payload.patterns] : []
  const command = stringValue(payload?.metadata?.command)
  const raw = patterns.length > 0 ? patterns.join(', ') : command
  return displayText(raw, MAX_REASON) || 'Approval requested'
}

/**
 * Normalize one runtime `permission.asked` payload into the kit's held-approval
 * shape. The native payload may contain a full command line; only the
 * display-safe reason, tool name and call id are exposed. The guard, version and
 * creation time are generated by the kit arbiter.
 */
export function approvalFromPermission(payload, { now = Date.now, expiresInMs = PERMISSION_TTL_MS } = {}) {
  if (!payload || typeof payload !== 'object') return null
  const approvalId = stringValue(payload.id)
  const sessionId = stringValue(payload.sessionID)
  if (approvalId.length === 0 || sessionId.length === 0) return null
  const permission = displayText(payload.permission, MAX_NAME)
  return {
    approval_id: approvalId,
    session_id: sessionId,
    tool_name: permission.length > 0 ? permission : 'permission',
    call_id: displayText(payload.tool?.callID, MAX_NAME),
    reason: approvalReason(payload),
    expires_at_unix_ms: now() + expiresInMs,
  }
}

export { DEFAULT_HISTORY_LIMIT }
