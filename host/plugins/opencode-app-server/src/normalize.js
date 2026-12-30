/**
 * Pure normalization from OpenCode v2 runtime payloads to RFC v1 records.
 *
 * No I/O, no state: every function maps a native v2 object onto the RFC v1
 * section 8 shape. Internal plumbing messages (`agent_selected`,
 * `model_selected`, `location_switched`, `synthetic`, `system`, `skill`,
 * `idle`) and raw tool arguments are dropped rather than surfaced as
 * conversation text.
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
 * An attachment block/content for a native file part. OpenCode v2 plugin
 * contexts expose no binary pull API, so metadata renders honestly with
 * `available:false` and `native:null`.
 */
export function attachmentContent(part) {
  return {
    media_type: mediaTypeOf(part?.mime ?? part?.mediaType),
    name: sanitizeName(part?.filename ?? part?.name ?? part?.url ?? part?.path, 'attachment'),
    size: Number.isSafeInteger(part?.size) && part.size >= 0 ? part.size : 0,
    available: false,
    native: null,
  }
}

function attachmentBlock(part) {
  return { type: 'attachment', ...attachmentContent(part) }
}

function toolContentBlocks(content) {
  if (!Array.isArray(content)) return []
  const result = []
  for (const item of content) {
    if (!item || typeof item !== 'object') continue
    if (item.type === 'text' && typeof item.text === 'string' && item.text.length > 0) {
      result.push({ type: 'text', text: item.text })
    } else if (item.type === 'file') {
      result.push({ type: 'attachment', ...attachmentContent(item) })
    }
  }
  return result
}

/**
 * Map a native OpenCode v2 assistant tool part (`Session.Message.Assistant.Tool`)
 * onto an RFC `ToolActivity` block.
 */
export function toolActivity(part) {
  const state = part?.state ?? {}
  const status = state.status
  const activity = {
    type: 'tool_activity',
    call_id: displayText(part?.id, MAX_NAME),
    name: displayText(part?.name, MAX_NAME) || 'tool',
    outcome: 'unspecified',
  }
  const summary = displayText(state.metadata?.title, MAX_TOOL_SUMMARY)
  if (summary.length > 0) activity.summary = summary
  if (status === 'completed') {
    activity.stages = ['preparation', 'execution', 'settlement']
    activity.outcome = 'succeeded'
    const result = toolContentBlocks(state.content)
    if (result.length > 0) activity.result = result
  } else if (status === 'error') {
    activity.stages = ['preparation', 'execution', 'settlement']
    activity.outcome = 'failed'
    activity.failure_code = 'tool_error'
    const result = toolContentBlocks(state.content)
    const errorMessage = typeof state.error === 'string'
      ? state.error
      : stringValue(state.error?.message)
    if (errorMessage.length > 0 && result.length === 0) {
      result.push({ type: 'text', text: errorMessage })
    }
    if (result.length > 0) activity.result = result
  } else if (status === 'running') {
    activity.stages = ['preparation', 'execution']
  } else {
    activity.stages = ['preparation']
  }
  return activity
}

/**
 * Project one OpenCode v2 assistant content part onto a history block.
 */
export function blockFromPart(part) {
  if (!part || typeof part !== 'object') return null
  switch (part.type) {
    case 'text': {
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
    default:
      return null
  }
}

function textOfBlocks(blocks) {
  return blocks
    .filter(block => block.type === 'text')
    .map(block => block.text)
    .join('\n')
}

function shellBlock(message) {
  const status = message.status
  const activity = {
    type: 'tool_activity',
    call_id: displayText(message.shellID, MAX_NAME),
    name: 'shell',
    outcome: 'unspecified',
  }
  const summary = displayText(message.command, MAX_TOOL_SUMMARY)
  if (summary.length > 0) activity.summary = summary
  const output = stringValue(message.output?.output)
  if (status === 'exited' && (message.exit === 0 || message.exit === undefined)) {
    activity.stages = ['preparation', 'execution', 'settlement']
    activity.outcome = 'succeeded'
    if (output.length > 0) activity.result = [{ type: 'text', text: output }]
  } else if (status === 'exited' || status === 'timeout' || status === 'killed') {
    activity.stages = ['preparation', 'execution', 'settlement']
    activity.outcome = 'failed'
    activity.failure_code = 'tool_error'
    if (output.length > 0) activity.result = [{ type: 'text', text: output }]
  } else {
    activity.stages = ['preparation', 'execution']
  }
  return activity
}

/**
 * Normalize one committed OpenCode v2 `Session.Message.Info` into an RFC
 * `Message`, or `null` for internal plumbing records.
 */
export function normalizeMessage(message) {
  if (!message || typeof message !== 'object') return null
  const id = stringValue(message.id)
  if (id.length === 0) return null
  const authored = clampTimestamp(message.time?.created)
  switch (message.type) {
    case 'user': {
      const blocks = []
      const text = stringValue(message.text)
      if (text.length > 0) blocks.push({ type: 'text', text })
      if (Array.isArray(message.files)) {
        for (const file of message.files) blocks.push(attachmentBlock(file))
      }
      return {
        message_id: id,
        role: 'user',
        authored_at_unix_ms: authored,
        text,
        delivery_id: id,
        ...(blocks.length > 0 ? { blocks } : {}),
      }
    }
    case 'assistant': {
      const content = Array.isArray(message.content) ? message.content : []
      const blocks = []
      for (const part of content) {
        const block = blockFromPart(part)
        if (block) blocks.push(block)
      }
      if (message.retry && typeof message.retry === 'object') {
        blocks.push({
          type: 'notice',
          category: 'retry',
          state: 'scheduled',
          summary: 'Model request retry scheduled',
        })
      }
      return {
        message_id: id,
        role: 'assistant',
        authored_at_unix_ms: authored,
        text: textOfBlocks(blocks),
        origin_attempt: id,
        ...(blocks.length > 0 ? { blocks } : {}),
      }
    }
    case 'shell': {
      return {
        message_id: id,
        role: 'assistant',
        authored_at_unix_ms: authored,
        text: '',
        origin_attempt: id,
        blocks: [shellBlock(message)],
      }
    }
    case 'compaction': {
      const state = message.status === 'failed'
        ? 'failed'
        : message.status === 'running'
          ? 'active'
          : 'completed'
      return {
        message_id: id,
        role: 'notice',
        authored_at_unix_ms: authored,
        text: '',
        blocks: [{ type: 'notice', category: 'compaction', state }],
      }
    }
    case 'agent-switched':
    case 'model-switched':
    case 'location-switched':
    case 'synthetic':
    case 'system':
    case 'skill':
    case 'idle':
      return null
    default:
      return {
        message_id: id,
        role: 'notice',
        authored_at_unix_ms: authored,
        text: '',
        blocks: [{ type: 'notice', category: 'unsupported_content', state: 'completed' }],
      }
  }
}

/** Whether an OpenCode v2 `Session.Info` is currently executing a turn. */
export function isSessionRunning(session) {
  const busy = session?.time?.busy
  if (!Number.isFinite(busy)) return false
  const idle = session?.time?.idle
  return !Number.isFinite(idle) || busy > idle
}

/** Normalize one native OpenCode v2 `Session.Info` into an RFC `SessionSummary`. */
export function normalizeSessionSummary(session, { directory, running, needsConfirmation } = {}) {
  const sessionDir = typeof session?.location?.directory === 'string' && session.location.directory.length > 0
    ? session.location.directory
    : directory
  return {
    session_id: stringValue(session?.id),
    title: stringValue(session?.title),
    ...(typeof sessionDir === 'string' && sessionDir.length > 0 ? { cwd: sessionDir } : {}),
    updated_at_unix_ms: clampTimestamp(session?.time?.updated),
    running: running === true,
    queued_prompts: 0,
    archived: Number.isFinite(session?.time?.archived),
    needs_confirmation: needsConfirmation === true,
  }
}

function selectionFromModelRef(ref) {
  if (!ref || typeof ref !== 'object') return null
  const provider = stringValue(ref.providerID)
  const model = stringValue(ref.id) || stringValue(ref.modelID)
  if (provider.length === 0 || model.length === 0) return null
  return { provider, model }
}

/**
 * Normalize OpenCode v2 `model.list` + `provider.list` + `model.default` onto
 * the RFC `model.list` result.
 */
export function normalizeModelCatalog({ models = [], providers = [], defaultModel = null } = {}) {
  const providerNames = new Map()
  for (const provider of Array.isArray(providers) ? providers : []) {
    const id = stringValue(provider?.id)
    if (id.length > 0) providerNames.set(id, stringValue(provider?.name) || id)
  }
  const byProvider = new Map()
  for (const model of Array.isArray(models) ? models : []) {
    const providerId = stringValue(model?.providerID)
    const modelId = stringValue(model?.id) || stringValue(model?.modelID)
    if (providerId.length === 0 || modelId.length === 0) continue
    let group = byProvider.get(providerId)
    if (!group) {
      group = { id: providerId, name: providerNames.get(providerId) ?? providerId, models: [] }
      byProvider.set(providerId, group)
    }
    if (group.models.some(existing => existing.id === modelId)) continue
    group.models.push({ id: modelId, name: stringValue(model?.name) || modelId })
  }
  return {
    groups: [...byProvider.values()],
    default_selection: selectionFromModelRef(defaultModel),
    failures: [],
    effect_scope: MODEL_EFFECT_SCOPE,
    complete: true,
  }
}

function approvalReason(payload) {
  const explicit = displayText(payload?.message, MAX_REASON)
  if (explicit.length > 0) return explicit
  const resources = Array.isArray(payload?.resources)
    ? payload.resources.filter(item => typeof item === 'string' && item.length > 0)
    : []
  const command = stringValue(payload?.metadata?.command)
  const raw = resources.length > 0 ? resources.join(', ') : command
  return displayText(raw, MAX_REASON) || 'Approval requested'
}

/**
 * Normalize one OpenCode v2 `Permission.Request` (`permission.asked` data or
 * `permission.list` element) into the kit's held-approval shape.
 */
export function approvalFromPermission(payload, { now = Date.now, expiresInMs = PERMISSION_TTL_MS } = {}) {
  if (!payload || typeof payload !== 'object') return null
  const approvalId = stringValue(payload.id)
  const sessionId = stringValue(payload.sessionID)
  if (approvalId.length === 0 || sessionId.length === 0) return null
  const action = displayText(payload.action, MAX_NAME)
  return {
    approval_id: approvalId,
    session_id: sessionId,
    tool_name: action.length > 0 ? action : 'permission',
    call_id: displayText(payload.source?.id, MAX_NAME),
    reason: approvalReason(payload),
    expires_at_unix_ms: now() + expiresInMs,
  }
}

export { DEFAULT_HISTORY_LIMIT, selectionFromModelRef }
