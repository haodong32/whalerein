/**
 * Event-sourced and list-hydrated interactive questions for OpenCode v2 forms.
 *
 * OpenCode v2 emits `form.created` / `form.replied` / `form.cancelled` on the
 * event stream and exposes `ctx.session.form.{list,reply,cancel}`. Each pending
 * form becomes one App Server Protocol v1 question batch (`question.list`,
 * `question.answer`, `question.cancel`) with monotonic observation stamps and
 * guard-checked CAS resolution.
 */

import { randomUUID } from 'node:crypto'

import { ERROR, fingerprint, requiredString, rpcError } from '@whalerein/app-server-kit'

function stringOf(value) {
  return typeof value === 'string' && value.length > 0 ? value : undefined
}

function normalizeOptions(field) {
  if (field.type === 'boolean') {
    return [{ label: 'Yes' }, { label: 'No' }]
  }
  if (!Array.isArray(field.options)) return []
  const options = []
  for (const option of field.options) {
    if (!option || typeof option !== 'object') continue
    const label = stringOf(option.label) ?? stringOf(option.value)
    if (!label) continue
    const description = stringOf(option.description)
    options.push({
      label,
      ...(description ? { description } : {}),
    })
  }
  return options
}

function normalizeField(field, formTitle) {
  if (!field || typeof field !== 'object' || field.hidden === true) return null
  const id = stringOf(field.key)
  if (!id) return null
  const title = stringOf(field.title)
  const question = title ?? formTitle ?? id
  const detail = stringOf(field.description)
  const header = formTitle && title && formTitle !== title ? formTitle : undefined
  return {
    id,
    question,
    ...(detail ? { detail } : {}),
    ...(header ? { header } : {}),
    options: normalizeOptions(field),
    multiSelect: field.type === 'multiselect',
  }
}

/** Convert an OpenCode v2 `Form.Info` into an RFC v1 question batch item. */
export function normalizeForm(form, { epoch, version = 1 } = {}) {
  if (!form || typeof form !== 'object') return null
  const questionId = stringOf(form.id)
  const sessionId = stringOf(form.sessionID)
  if (!questionId || !sessionId) return null
  const formTitle = stringOf(form.title)
  const fields = Array.isArray(form.fields) ? form.fields : []
  const questions = []
  for (const field of fields) {
    const normalized = normalizeField(field, formTitle)
    if (normalized) questions.push(normalized)
  }
  if (questions.length === 0) return null
  const sourceEpoch = epoch ?? 'opencode'
  return {
    question_id: questionId,
    session_id: sessionId,
    source_epoch: sourceEpoch,
    answerable: true,
    guard: fingerprint([sourceEpoch, questionId, 'open', questions]),
    version,
    state: 'open',
    questions,
  }
}

function optionValueFor(field, label) {
  if (!Array.isArray(field.options)) return label
  const match = field.options.find(opt => opt?.label === label || opt?.value === label)
  return stringOf(match?.value) ?? label
}

/** Map RFC v1 `question.answer` entries back to an OpenCode v2 `Form.Answer`. */
export function toFormAnswer(form, answerPayload) {
  const answers = answerPayload?.answers
  if (!Array.isArray(answers)) {
    throw rpcError(ERROR.INVALID_PARAMS, 'invalid question answer')
  }
  const byId = new Map()
  for (const entry of answers) {
    if (!entry || typeof entry !== 'object' || typeof entry.id !== 'string') {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid question answer')
    }
    if (!Array.isArray(entry.selected) || !entry.selected.every(v => typeof v === 'string')) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid question answer')
    }
    if (entry.custom !== undefined && typeof entry.custom !== 'string') {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid question answer')
    }
    byId.set(entry.id, entry)
  }

  const result = {}
  const fields = Array.isArray(form.fields) ? form.fields : []
  for (const field of fields) {
    if (!field || typeof field !== 'object' || typeof field.key !== 'string') continue
    if (field.hidden === true) {
      if (field.default !== undefined) result[field.key] = field.default
      continue
    }
    const submitted = byId.get(field.key)
    if (!submitted) {
      if (field.default !== undefined) result[field.key] = field.default
      continue
    }
    const custom = stringOf(submitted.custom)
    const selected = submitted.selected
    if (field.type === 'multiselect') {
      const values = selected.map(label => optionValueFor(field, label))
      if (custom) values.push(custom)
      result[field.key] = values
    } else if (field.type === 'boolean') {
      const raw = (custom ?? selected[0] ?? '').trim().toLowerCase()
      if (raw === 'yes' || raw === 'true' || raw === '1') result[field.key] = true
      else if (raw === 'no' || raw === 'false' || raw === '0') result[field.key] = false
      else throw rpcError(ERROR.INVALID_PARAMS, 'invalid boolean answer')
    } else if (field.type === 'number' || field.type === 'integer') {
      const parsed = Number(custom ?? selected[0])
      if (!Number.isFinite(parsed) || (field.type === 'integer' && !Number.isInteger(parsed))) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid numeric answer')
      }
      result[field.key] = parsed
    } else {
      const chosen = selected.length > 0 ? optionValueFor(field, selected[0]) : undefined
      const value = custom ?? chosen ?? (field.default !== undefined ? String(field.default) : '')
      result[field.key] = value
    }
  }
  return result
}

/**
 * Create the OpenCode v2 form-to-question bridge for one plugin instance.
 */
export function createQuestions({ client, onChanged } = {}) {
  const open = new Map()
  const inFlight = new Set()
  const epoch = randomUUID()
  let revision = 0
  let nextVersion = 1

  function notify(sessionId) {
    revision += 1
    if (sessionId) onChanged?.(sessionId)
  }

  function upsert(form) {
    if (!form || typeof form !== 'object') return null
    const id = stringOf(form.id)
    const sessionId = stringOf(form.sessionID)
    if (!id || !sessionId) return null
    const existing = open.get(id)
    const version = existing ? existing.version : nextVersion++
    const item = normalizeForm(form, { epoch, version })
    if (!item) return null
    const changed = !existing || existing.item.guard !== item.guard
    open.set(id, { form, item, sessionId, version })
    if (changed) notify(sessionId)
    return item
  }

  function remove(formId, fallbackSessionId) {
    const id = stringOf(formId)
    if (!id) return false
    const existing = open.get(id)
    if (!existing) return false
    open.delete(id)
    notify(existing.sessionId ?? fallbackSessionId)
    return true
  }

  function created(payload) {
    const form = payload?.form ?? payload
    return upsert(form)
  }

  function replied(payload) {
    return remove(payload?.id ?? payload?.formID, stringOf(payload?.sessionID))
  }

  function cancelled(payload) {
    return remove(payload?.id ?? payload?.formID, stringOf(payload?.sessionID))
  }

  async function hydrate(sessionId) {
    if (typeof client?.formList !== 'function' || typeof sessionId !== 'string' || sessionId.length === 0) {
      return 0
    }
    let forms
    try {
      forms = await client.formList(sessionId)
    } catch {
      return 0
    }
    const list = Array.isArray(forms) ? forms : []
    const activeIds = new Set()
    for (const form of list) {
      const id = stringOf(form?.id)
      if (id) activeIds.add(id)
      upsert(form)
    }
    for (const [id, entry] of open) {
      if (entry.sessionId === sessionId && !activeIds.has(id)) {
        open.delete(id)
        notify(sessionId)
      }
    }
    return list.length
  }

  function hasOpen(sessionId) {
    for (const entry of open.values()) {
      if (sessionId === undefined || entry.sessionId === sessionId) return true
    }
    return false
  }

  async function list(params = {}) {
    const sessionId = params.session_id
    if (sessionId !== undefined && (typeof sessionId !== 'string' || sessionId.length === 0)) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid session_id')
    }
    if (sessionId) await hydrate(sessionId)
    const items = []
    for (const entry of open.values()) {
      if (sessionId === undefined || entry.sessionId === sessionId) {
        items.push(entry.item)
      }
    }
    return {
      availability: 'available',
      stamp: { observation_epoch: epoch, revision },
      items,
    }
  }

  async function answer(params = {}) {
    const questionId = requiredString(params.question_id, 'question_id')
    const guard = requiredString(params.guard, 'guard')
    const entry = open.get(questionId)
    if (!entry || inFlight.has(questionId)) return { outcome: 'already_resolved' }
    if (entry.item.guard !== guard) throw rpcError(ERROR.GUARD_MISMATCH, 'guard_mismatch')
    const formAnswer = toFormAnswer(entry.form, params.answer)
    inFlight.add(questionId)
    try {
      await client.formReply(entry.sessionId, questionId, formAnswer)
    } finally {
      inFlight.delete(questionId)
    }
    if (open.delete(questionId)) notify(entry.sessionId)
    return { outcome: 'confirmed' }
  }

  async function cancel(params = {}) {
    const questionId = requiredString(params.question_id, 'question_id')
    const guard = requiredString(params.guard, 'guard')
    const entry = open.get(questionId)
    if (!entry || inFlight.has(questionId)) return { outcome: 'already_resolved' }
    if (entry.item.guard !== guard) throw rpcError(ERROR.GUARD_MISMATCH, 'guard_mismatch')
    inFlight.add(questionId)
    try {
      await client.formCancel(entry.sessionId, questionId)
    } finally {
      inFlight.delete(questionId)
    }
    if (open.delete(questionId)) notify(entry.sessionId)
    return { outcome: 'cancelled' }
  }

  function closeSession(sessionId) {
    let removed = false
    for (const [id, entry] of open) {
      if (entry.sessionId === sessionId) {
        open.delete(id)
        removed = true
      }
    }
    if (removed) notify(sessionId)
  }

  function clear() {
    open.clear()
    inFlight.clear()
  }

  return {
    created,
    replied,
    cancelled,
    hydrate,
    hasOpen,
    closeSession,
    clear,
    methods: {
      'question.list': list,
      'question.answer': answer,
      'question.cancel': cancel,
    },
  }
}
