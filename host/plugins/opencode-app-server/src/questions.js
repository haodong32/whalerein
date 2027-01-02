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

/**
 * Map RFC v1 `question.answer` entries back to an OpenCode v2 `Form.Answer`.
 *
 * Validation mirrors the DSH question bridge (RFC v1 §9.4): `answers` must
 * cover every visible question in the batch exactly once, IDs must be known
 * and unique, selections must name offered labels, single-select questions
 * accept at most one distinct label, and a question that offers labels needs
 * either one chosen label or custom text. Hidden fields are not part of the
 * public batch; their native defaults are applied here.
 */
export function toFormAnswer(form, answerPayload) {
  const answers = answerPayload?.answers
  const fields = Array.isArray(form?.fields) ? form.fields : []
  const visibleFields = []
  const fieldById = new Map()
  for (const field of fields) {
    if (!field || typeof field !== 'object' || field.hidden === true) continue
    const key = stringOf(field.key)
    if (!key || fieldById.has(key)) continue
    fieldById.set(key, field)
    visibleFields.push(field)
  }
  if (!Array.isArray(answers) || answers.length !== visibleFields.length) {
    throw rpcError(ERROR.INVALID_PARAMS, 'answer must cover every question')
  }
  const byId = new Map()
  for (const entry of answers) {
    if (!entry || typeof entry !== 'object' || typeof entry.id !== 'string') {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid question answer')
    }
    const field = fieldById.get(entry.id)
    if (!field || byId.has(entry.id)) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid question answer')
    }
    if (!Array.isArray(entry.selected) || !entry.selected.every(v => typeof v === 'string')) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid question answer')
    }
    if (entry.custom !== undefined && typeof entry.custom !== 'string') {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid question answer')
    }
    const multiSelect = field.type === 'multiselect'
    const offered = new Set(normalizeOptions(field).map(option => option.label))
    const custom = stringOf(entry.custom)
    const duplicateLabel = new Set(entry.selected).size !== entry.selected.length
    const tooMany = !multiSelect && entry.selected.length > 1
    const unoffered = entry.selected.some(label => !offered.has(label))
    const missingRequired = !multiSelect && offered.size > 0 && entry.selected.length === 0 && custom === undefined
    if (duplicateLabel || tooMany || unoffered || missingRequired) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid question selection')
    }
    byId.set(entry.id, { entry, field, custom, selected: entry.selected })
  }

  const result = {}
  for (const field of fields) {
    if (!field || typeof field !== 'object') continue
    const key = stringOf(field.key)
    if (!key) continue
    if (field.hidden === true) {
      if (field.default !== undefined) result[key] = field.default
      continue
    }
    const submitted = byId.get(key)
    if (!submitted) continue
    const { custom, selected } = submitted
    if (field.type === 'multiselect') {
      const values = selected.map(label => optionValueFor(field, label))
      if (custom) values.push(custom)
      result[key] = values
    } else if (field.type === 'boolean') {
      const raw = (custom ?? selected[0] ?? '').trim().toLowerCase()
      if (raw === 'yes' || raw === 'true' || raw === '1') result[key] = true
      else if (raw === 'no' || raw === 'false' || raw === '0') result[key] = false
      else throw rpcError(ERROR.INVALID_PARAMS, 'invalid boolean answer')
    } else if (field.type === 'number' || field.type === 'integer') {
      const parsed = Number(custom ?? selected[0])
      if (!Number.isFinite(parsed) || (field.type === 'integer' && !Number.isInteger(parsed))) {
        throw rpcError(ERROR.INVALID_PARAMS, 'invalid numeric answer')
      }
      result[key] = parsed
    } else {
      const chosen = selected.length > 0 ? optionValueFor(field, selected[0]) : undefined
      const value = custom ?? chosen ?? (field.default !== undefined ? String(field.default) : '')
      result[key] = value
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
  // Resolved-form tombstones. A native `form.list` snapshot (or another
  // hydrate) that started before a form was answered, cancelled, or retired
  // must never re-add that form. Only a newer `form.created` event clears a
  // tombstone. `reopenedAfter` lets a hydrate that started after a
  // hydrate-driven retirement re-open the ID if native state lists it again;
  // explicit resolutions (answer/cancel/replied/cancelled/close) never yield
  // to native state.
  const resolved = new Map()
  let revision = 0
  let nextVersion = 1
  // Monotonic counter for event-driven open-form mutations. `hydrate` uses it
  // to avoid overwriting or pruning state that arrived while its native list
  // read was in flight.
  let mutationRevision = 0
  // Monotonic order of hydrate starts, used to let the newest native snapshot
  // win when concurrent hydrates resolve out of order.
  let hydrateSeq = 0

  function notify(sessionId) {
    revision += 1
    if (sessionId) onChanged?.(sessionId)
  }

  function upsert(form, nativeSeq = null) {
    if (!form || typeof form !== 'object') return null
    const id = stringOf(form.id)
    const sessionId = stringOf(form.sessionID)
    if (!id || !sessionId) return null
    const existing = open.get(id)
    const version = existing ? existing.version : nextVersion++
    const item = normalizeForm(form, { epoch, version })
    if (!item) return null
    const changed = !existing || existing.item.guard !== item.guard
    open.set(id, { form, item, sessionId, version, nativeSeq })
    if (changed) notify(sessionId)
    return item
  }

  // Remove an open form and remember it as resolved. `reopenedAfter` is the
  // hydrate sequence that retired it (a later hydrate may re-open it when the
  // native list proves it is live again), or Infinity for explicit resolution.
  function retire(formId, fallbackSessionId, reopenedAfter = Infinity) {
    const id = stringOf(formId)
    if (!id) return false
    const existing = open.get(id)
    if (existing) open.delete(id)
    const previous = resolved.get(id)
    const sessionId = existing?.sessionId ?? previous?.sessionId ?? fallbackSessionId
    if (existing || !previous) mutationRevision += 1
    resolved.set(id, { sessionId, reopenedAfter })
    if (existing) notify(existing.sessionId ?? fallbackSessionId)
    return !!existing
  }

  function created(payload) {
    const form = payload?.form ?? payload
    const id = stringOf(form?.id)
    // A form.created event is newer evidence that this ID is live again.
    if (id) resolved.delete(id)
    const item = upsert(form, null)
    if (item) mutationRevision += 1
    return item
  }

  function replied(payload) {
    return retire(payload?.id ?? payload?.formID, stringOf(payload?.sessionID), Infinity)
  }

  function cancelled(payload) {
    return retire(payload?.id ?? payload?.formID, stringOf(payload?.sessionID), Infinity)
  }

  async function hydrate(sessionId) {
    if (typeof client?.formList !== 'function' || typeof sessionId !== 'string' || sessionId.length === 0) {
      return 0
    }
    const seq = ++hydrateSeq
    const before = new Map()
    for (const [id, entry] of open) {
      if (entry.sessionId === sessionId) before.set(id, entry)
    }
    const beforeRevision = mutationRevision
    let forms
    try {
      forms = await client.formList(sessionId)
    } catch {
      return 0
    }
    // A malformed native snapshot is a failed read, not an empty inventory.
    if (!Array.isArray(forms)) return 0
    const list = forms
    const activeIds = new Set()
    for (const form of list) {
      const id = stringOf(form?.id)
      if (id) activeIds.add(id)
      if (id) {
        const tombstone = resolved.get(id)
        if (tombstone) {
          // Explicit resolutions never reopen from native state. A
          // hydrate-driven retirement only yields to a hydrate that started
          // after the retirement.
          if (tombstone.reopenedAfter === Infinity || seq <= tombstone.reopenedAfter) continue
          resolved.delete(id)
        }
      }
      const current = id ? open.get(id) : undefined
      // The entry changed (created, replaced, or retired) while formList was
      // in flight: the event-driven state is at least as fresh as the native
      // snapshot, so do not overwrite it with the older list read.
      if (current !== before.get(id) && beforeRevision !== mutationRevision) continue
      // Never let an older native snapshot overwrite a form already refreshed
      // by a newer hydrate.
      if (current && current.nativeSeq !== null && current.nativeSeq > seq) continue
      upsert(form, seq)
    }
    // Only forms observed before the native read are candidates for
    // retirement; a form created by an event during the await is not part of
    // the snapshot and must survive.
    for (const [id, entry] of before) {
      if (activeIds.has(id)) continue
      const current = open.get(id)
      if (!current) continue
      // An event-created/replaced entry is newer than this snapshot.
      if (current !== entry && current.nativeSeq === null) continue
      // A newer hydrate already observed the form as present.
      if (current.nativeSeq !== null && current.nativeSeq > seq) continue
      retire(id, sessionId, seq)
    }
    return list.length
  }

  /** Session IDs with an open form (for event-stream gap reconciliation). */
  function openSessionIds() {
    const sessions = new Set()
    for (const entry of open.values()) sessions.add(entry.sessionId)
    return sessions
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
    if (open.get(questionId) === entry) retire(questionId, entry.sessionId, Infinity)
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
    if (open.get(questionId) === entry) retire(questionId, entry.sessionId, Infinity)
    return { outcome: 'cancelled' }
  }

  function closeSession(sessionId) {
    let removed = false
    for (const [id, entry] of open) {
      if (entry.sessionId === sessionId) {
        open.delete(id)
        resolved.set(id, { sessionId, reopenedAfter: Infinity })
        removed = true
      }
    }
    if (removed) {
      mutationRevision += 1
      notify(sessionId)
    }
  }

  function clear() {
    if (open.size > 0) mutationRevision += 1
    resolved.clear()
    open.clear()
    inFlight.clear()
  }

  return {
    created,
    replied,
    cancelled,
    hydrate,
    hasOpen,
    openSessionIds,
    closeSession,
    clear,
    methods: {
      'question.list': list,
      'question.answer': answer,
      'question.cancel': cancel,
    },
  }
}
