/**
 * Client-scoped watch bookkeeping: subscription limits, cleanup registration,
 * opening-snapshot trimming, page-budget gaps and question-change ordering.
 * Product semantics (native follow iterators, settlement joins, projector
 * calls) stay in the product plugin.
 */

import { randomUUID } from 'node:crypto'

import { ERROR, rpcError } from './constants.js'
import { PAGE_BUDGET, requiredString } from './values.js'

const DEFAULT_MAX_WATCHES = 64
const DEFAULT_MAX_ACTIVITY = 4

function byteLength(value) {
  return Buffer.byteLength(JSON.stringify(value))
}

/**
 * Create the per-connection watch registry for one server.
 *
 * @param {object} [options]
 * @param {number} [options.maxPerClient=64] watches per client
 * @param {number} [options.pageBudget=PAGE_BUDGET] notification payload budget
 * @param {object|null} [options.channel] watch channel descriptor from the
 *   product spec; required only for `publish`/`publishSnapshot`/`gap`
 * @param {(entry: object) => void} [options.onClose] extra per-entry cleanup
 */
export function createWatchBook({ maxPerClient = DEFAULT_MAX_WATCHES, pageBudget = PAGE_BUDGET, channel = null, onClose } = {}) {
  if (!Number.isSafeInteger(maxPerClient) || maxPerClient < 1) throw new RangeError('maxPerClient must be a positive integer')
  if (onClose !== undefined && typeof onClose !== 'function') throw new TypeError('onClose must be a function')
  const byClient = new WeakMap()
  const bySession = new Map()
  const entries = new Map()

  function count(client) {
    return byClient.get(client)?.size ?? 0
  }

  function closeEntry(entry) {
    if (entry.closed) return
    entry.closed = true
    entry.controller.abort()
    byClient.get(entry.client)?.delete(entry.id)
    entries.delete(entry.id)
    const sessionEntries = bySession.get(entry.session_id)
    if (sessionEntries) {
      sessionEntries.delete(entry)
      if (sessionEntries.size === 0) bySession.delete(entry.session_id)
    }
    entry.client.cleanups?.delete(entry.cleanup)
    entry.onClose?.(entry)
    onClose?.(entry)
  }

  function publish(entry, method, params, onWrite) {
    if (entry.closed || entry.signal.aborted) return false
    entry.client.notify(method, params, onWrite)
    return true
  }

  function ensureChannel() {
    if (!channel) throw new Error('watch book has no channel; call client.notify directly')
    return channel
  }

  function open(client, { session_id, from_seq, questions = false, onClose: entryOnClose } = {}) {
    if (client?.signal?.aborted) throw rpcError(ERROR.UNAVAILABLE, 'client disconnected')
    const sessionId = requiredString(session_id, 'session_id')
    let subscriptions = byClient.get(client)
    if (!subscriptions) byClient.set(client, subscriptions = new Map())
    if (subscriptions.size >= maxPerClient) throw rpcError(ERROR.LIMIT_EXCEEDED, 'watch limit exceeded')
    const id = randomUUID()
    const controller = new AbortController()
    const entry = {
      id,
      client,
      session_id: sessionId,
      from_seq,
      questions: questions === true,
      ready: false,
      seq: undefined,
      snapshot: undefined,
      closed: false,
      controller,
      signal: controller.signal,
      pendingQuestionChange: false,
      onClose: entryOnClose,
    }
    entry.cleanup = () => closeEntry(entry)
    entry.close = entry.cleanup
    entry.setSnapshot = snapshot => {
      entry.snapshot = snapshot
      const seq = channel?.snapshotSeq?.(snapshot)
      if (Number.isSafeInteger(seq)) entry.seq = seq
      return entry
    }
    entry.gap = reason => {
      const spec = ensureChannel()
      publish(entry, spec.gapMethod, spec.gapParams({
        channel: entry.id,
        session: entry.session_id,
        latestSeq: entry.seq,
        reason,
      }))
    }
    entry.publishSnapshot = () => {
      if (entry.closed || entry.signal.aborted) return null
      const spec = ensureChannel()
      entry.ready = true
      let reason = null
      if (entry.from_seq !== undefined && entry.from_seq !== entry.seq) {
        reason = 'resume_unavailable'
        entry.gap(reason)
      }
      const snapshot = spec.trimSnapshot(entry.snapshot)
      entry.snapshot = snapshot
      if (byteLength(snapshot) > pageBudget) {
        reason = 'snapshot_too_large'
        entry.gap(reason)
      } else {
        publish(entry, spec.eventMethod, spec.eventParams({
          channel: entry.id,
          session: entry.session_id,
          seq: entry.seq,
          event: snapshot,
        }))
      }
      entry.flushQuestionChange()
      return reason
    }
    entry.publish = (event, onWrite) => {
      if (entry.closed || entry.signal.aborted) return false
      const spec = ensureChannel()
      const seq = spec.eventSeq(event)
      if (Number.isSafeInteger(seq)) entry.seq = seq
      if (byteLength(event) > pageBudget) {
        entry.gap('event_too_large')
        return false
      }
      return publish(entry, spec.eventMethod, spec.eventParams({
        channel: entry.id,
        session: entry.session_id,
        seq: entry.seq,
        event,
      }), onWrite)
    }
    entry.questionChanged = (method = 'questions.changed') => {
      if (entry.closed || entry.signal.aborted) return
      if (!entry.ready) {
        // The client does not know this watch ID yet; order the change after
        // the opening snapshot.
        entry.pendingQuestionChange = true
        return
      }
      entry.client.notify(method, { watch_id: entry.id, session_id: entry.session_id })
    }
    entry.flushQuestionChange = (method = 'questions.changed') => {
      if (!entry.pendingQuestionChange || entry.closed || entry.signal.aborted) return
      entry.pendingQuestionChange = false
      entry.client.notify(method, { watch_id: entry.id, session_id: entry.session_id })
    }
    subscriptions.set(id, entry.cleanup)
    entries.set(id, entry)
    if (entry.questions) {
      let sessionEntries = bySession.get(sessionId)
      if (!sessionEntries) bySession.set(sessionId, sessionEntries = new Set())
      sessionEntries.add(entry)
    }
    client.cleanups?.add(entry.cleanup)
    return entry
  }

  function get(client, watchId) {
    return entries.get(watchId)?.client === client ? entries.get(watchId) : undefined
  }

  function unwatch(client, watchId) {
    const entry = get(client, requiredString(watchId, 'watch_id'))
    if (!entry) return false
    entry.cleanup()
    return true
  }

  function closeClient(client) {
    const subscriptions = byClient.get(client)
    if (!subscriptions) return
    for (const close of [...subscriptions.values()]) close()
  }

  function closeAll() {
    for (const entry of [...entries.values()]) entry.cleanup()
  }

  function forSession(sessionId) {
    return [...(bySession.get(sessionId) ?? [])]
  }

  function questionChanged(sessionId, method = 'questions.changed') {
    for (const entry of forSession(sessionId)) entry.questionChanged(method)
  }

  return { open, get, unwatch, closeClient, closeAll, forSession, questionChanged, count, channel }
}

/**
 * Connection-wide activity subscriptions. The product attaches its native
 * listener lazily through `onActive` and detaches it in `onIdle`.
 */
export function createActivityBook({
  maxPerClient = DEFAULT_MAX_ACTIVITY,
  method = 'session.activity',
  params = ({ watch_id, payload }) => ({ watch_id, ...payload }),
  onActive,
  onIdle,
} = {}) {
  if (!Number.isSafeInteger(maxPerClient) || maxPerClient < 1) throw new RangeError('maxPerClient must be a positive integer')
  if (typeof method !== 'string' || method.length === 0) throw new TypeError('activity method must be a non-empty string')
  if (typeof params !== 'function') throw new TypeError('activity params must be a function')
  if (onActive !== undefined && typeof onActive !== 'function') throw new TypeError('onActive must be a function')
  if (onIdle !== undefined && typeof onIdle !== 'function') throw new TypeError('onIdle must be a function')
  const subscriptions = new Map()
  let active = false

  function count(client) {
    let total = 0
    for (const entry of subscriptions.values()) if (entry.client === client) total += 1
    return total
  }

  function releaseIfIdle() {
    if (!active || subscriptions.size > 0) return
    active = false
    onIdle?.()
  }

  function subscribe(client) {
    if (client?.signal?.aborted) throw rpcError(ERROR.UNAVAILABLE, 'client disconnected')
    if (count(client) >= maxPerClient) throw rpcError(ERROR.LIMIT_EXCEEDED, 'activity watch limit exceeded')
    if (!active) {
      active = true
      onActive?.()
    }
    const watch_id = randomUUID()
    const cleanup = () => {
      if (!subscriptions.delete(watch_id)) return
      client.cleanups?.delete(cleanup)
      releaseIfIdle()
    }
    subscriptions.set(watch_id, { client, cleanup })
    client.cleanups?.add(cleanup)
    return { watch_id }
  }

  function unsubscribe(client, watchId) {
    const watch_id = requiredString(watchId, 'watch_id')
    const entry = subscriptions.get(watch_id)
    if (entry?.client === client) entry.cleanup()
    return { ok: true }
  }

  function broadcast(payload) {
    let delivered = 0
    for (const [watch_id, entry] of subscriptions) {
      if (entry.client.signal?.aborted) continue
      entry.client.notify(method, params({ watch_id, payload }))
      delivered += 1
    }
    return delivered
  }

  function close() {
    for (const entry of [...subscriptions.values()]) entry.cleanup()
    releaseIfIdle()
  }

  return { subscribe, unsubscribe, broadcast, close, count, size: () => subscriptions.size, method }
}
