/**
 * Approval arbitration shared by local UI answers and remote `approval.decide`
 * calls. The product supplies the item mapping (session, tool, call, audit)
 * through the `capture` hook; arbitration, receipts, expiry and subscriptions
 * stay product-neutral.
 */

import { randomBytes } from 'node:crypto'

import { combineAndRestore } from './combined-signal.js'
import { ERROR, rpcError } from './constants.js'

const LOCAL_OUTCOMES = new Set(['allowed-once', 'allowed-always', 'rejected', 'cancelled'])
const DEFAULT_TTL_MS = 300_000
const DEFAULT_MAX_PENDING = 128
const DEFAULT_MAX_RECEIPTS = 256
const DEFAULT_MAX_SUBSCRIPTIONS = 16

function randomId() {
  return randomBytes(16).toString('hex')
}

/**
 * Create an approval arbiter for one plugin instance.
 *
 * @param {object} [options]
 * @param {number} [options.ttlMs=300000] decision window
 * @param {(context: {session: object, request: object, hasItem: (predicate: (item: object) => boolean) => boolean}) => object} [options.capture]
 *   product hook returning additional approval item fields (for example
 *   `audit_id`); kit-owned identity and timestamps always win
 * @param {number} [options.maxPending]
 * @param {number} [options.maxReceipts]
 * @param {number} [options.maxSubscriptions]
 */
export function createApprovalArbiter({
  ttlMs = DEFAULT_TTL_MS,
  capture,
  maxPending = DEFAULT_MAX_PENDING,
  maxReceipts = DEFAULT_MAX_RECEIPTS,
  maxSubscriptions = DEFAULT_MAX_SUBSCRIPTIONS,
} = {}) {
  if (!Number.isSafeInteger(ttlMs) || ttlMs < 1 || ttlMs > 2_147_483_647) {
    throw new RangeError('approvalTtlMs must fit a positive Node.js timer')
  }
  if (capture !== undefined && typeof capture !== 'function') throw new TypeError('capture must be a function')
  const pending = new Map()
  const recent = new Map()
  const subscriptions = new Map()
  let closed = false

  function hasItem(predicate) {
    for (const entry of pending.values()) if (predicate(entry.item)) return true
    for (const entry of recent.values()) if (predicate(entry.item)) return true
    return false
  }

  function notify(entry, kind, receipt) {
    for (const [subscription_id, subscription] of subscriptions) {
      if (!subscription.session || subscription.session === entry.item.session_id) {
        subscription.client.notify('approval.changed', { subscription_id, kind, approval: entry.item, ...receipt })
      }
    }
  }

  function list({ session_id } = {}) {
    if (session_id !== undefined && (typeof session_id !== 'string' || !session_id)) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid_params')
    }
    return {
      items: [...pending.values()]
        .map(entry => entry.item)
        .filter(item => !session_id || item.session_id === session_id),
    }
  }

  function unsubscribe({ subscription_id }, client) {
    const subscription = subscriptions.get(subscription_id)
    if (subscription?.client === client) {
      subscriptions.delete(subscription_id)
      client.cleanups.delete(subscription.cleanup)
    }
    return { ok: true }
  }

  function subscribe(params = {}, client) {
    if (client?.signal?.aborted) throw rpcError(ERROR.UNAVAILABLE, 'client disconnected')
    const { items } = list(params)
    let count = 0
    for (const subscription of subscriptions.values()) {
      if (subscription.client === client) count++
    }
    if (count >= maxSubscriptions) throw rpcError(ERROR.LIMIT_EXCEEDED, 'limit_exceeded')
    const subscription_id = randomId()
    const cleanup = () => unsubscribe({ subscription_id }, client)
    subscriptions.set(subscription_id, { client, session: params.session_id, cleanup })
    client.cleanups.add(cleanup)
    return { subscription_id, pending: items }
  }

  function finish(entry, kind, outcome, winner) {
    if (!pending.delete(entry.item.approval_id)) return
    clearTimeout(entry.timer)
    entry.signal?.removeEventListener('abort', entry.abort)
    entry.local.abort()
    const receipt = {
      winner,
      decision: outcome === 'allowed-once' || outcome === 'allowed-always' ? 'approve' : 'reject',
      settled_at_unix_ms: Date.now(),
    }
    recent.set(entry.item.approval_id, { item: entry.item, kind, receipt })
    if (recent.size > maxReceipts) recent.delete(recent.keys().next().value)
    notify(entry, kind, receipt)
    entry.resolve(outcome)
    return receipt
  }

  function decide({ approval_id, guard, version, decision }) {
    if (decision !== 'approve' && decision !== 'reject') throw rpcError(ERROR.INVALID_PARAMS, 'invalid_params')
    const entry = pending.get(approval_id)
    const settled = recent.get(approval_id)
    const item = entry?.item ?? settled?.item
    if (!item) throw rpcError(ERROR.NOT_FOUND, 'not_found')
    if (guard !== item.guard || version !== item.version) throw rpcError(ERROR.GUARD_MISMATCH, 'guard_mismatch')
    if (settled) return { outcome: settled.kind === 'expired' ? 'expired' : 'already_resolved', ...settled.receipt }
    if (Date.now() >= item.expires_at_unix_ms) {
      return { outcome: 'expired', ...finish(entry, 'expired', 'unavailable', null) }
    }
    return {
      outcome: 'confirmed',
      ...finish(entry, 'resolved', decision === 'approve' ? 'allowed-once' : 'rejected', 'remote'),
    }
  }

  function buildItem(session, request) {
    const created = Date.now()
    let captured = {}
    if (capture) {
      const result = capture({ session, request, hasItem })
      if (result !== undefined) {
        if (result === null || typeof result !== 'object' || Array.isArray(result)) {
          throw new TypeError('approval capture must return an object')
        }
        captured = result
      }
    }
    return {
      session_id: '',
      tool_name: '',
      call_id: '',
      reason: '',
      audit_id: undefined,
      ...captured,
      approval_id: randomId(),
      guard: randomId(),
      version: 1,
      created_at_unix_ms: created,
      expires_at_unix_ms: created + ttlMs,
    }
  }

  // Shared registration for locally created approvals (`requestApproval`) and
  // externally discovered ones (`hold`): one pending entry, one timer, one
  // caller-abort subscription and one local-vs-remote race.
  function registerEntry({ item, request, signal, next, delay }) {
    let resolve
    const promise = new Promise(resolver => { resolve = resolver })
    const local = new AbortController()
    // Match the question broker: when the remote decision wins or expires,
    // cancel the downstream local waiter without aborting the native tool.
    const { restore } = combineAndRestore(request, signal, local.signal)
    const entry = { item, resolve, signal, local }
    entry.abort = () => finish(entry, 'cancelled', 'cancelled', null)
    entry.timer = setTimeout(() => finish(entry, 'expired', 'unavailable', null), delay).unref()
    signal?.addEventListener('abort', entry.abort, { once: true })
    pending.set(item.approval_id, entry)
    notify(entry, 'asked')
    void Promise.resolve().then(() => local.signal.aborted ? undefined : next()).then(outcome => {
      if (LOCAL_OUTCOMES.has(outcome)) {
        finish(entry, outcome === 'cancelled' ? 'cancelled' : 'resolved', outcome, 'local')
      }
    }).catch(() => {
      // The remote decision window stays open if no local answerer succeeds.
    }).finally(restore)
    return promise
  }

  function requestApproval(request, next) {
    const session = request?.agent?.session
    if (closed || !session?.id || pending.size >= maxPending) return next()
    if (request.signal?.aborted) return 'cancelled'
    return registerEntry({
      item: buildItem(session, request),
      request,
      signal: request.signal,
      next,
      delay: ttlMs,
    })
  }

  /**
   * Hold an approval that was discovered outside the local hook (products
   * whose permission requests arrive on a native event stream). The caller
   * supplies the product-visible `approval` fields and a local `next` answerer;
   * the entry then participates in listing, subscriptions, decisions, expiry
   * and `close` exactly like one created by `requestApproval`.
   *
   * @param {object} options
   * @param {object} options.approval `{approval_id, session_id, tool_name,
   *   call_id, reason, audit_id?, expires_at_unix_ms?, guard?, version?}`
   * @param {() => (string | Promise<string>)} options.next local answerer
   * @param {object} [options.request] carrier whose `signal` is forwarded
   * @param {AbortSignal} [options.signal] caller abort signal
   * @returns {Promise<string>} the winning local/remote outcome
   */
  function hold({ approval, request, next, signal } = {}) {
    if (approval === null || typeof approval !== 'object' || Array.isArray(approval)) {
      throw new TypeError('hold requires an approval object')
    }
    if (typeof next !== 'function') throw new TypeError('hold requires a next function')
    const { approval_id } = approval
    if (typeof approval_id !== 'string' || approval_id.length === 0) {
      throw new TypeError('hold requires a non-empty approval_id')
    }
    const expiresAt = approval.expires_at_unix_ms
    if (expiresAt !== undefined && (!Number.isSafeInteger(expiresAt) || expiresAt < 0)) {
      throw new TypeError('hold requires a non-negative integer expires_at_unix_ms')
    }
    // Reusing an ID would overwrite a live entry or shadow a terminal receipt.
    if (pending.has(approval_id) || recent.has(approval_id)) {
      throw new Error(`approval_id is already known: ${approval_id}`)
    }
    const callerSignal = signal ?? request?.signal
    if (closed || pending.size >= maxPending) return next()
    if (callerSignal?.aborted) return 'cancelled'
    const created = Date.now()
    const item = {
      session_id: '',
      tool_name: '',
      call_id: '',
      reason: '',
      audit_id: undefined,
      ...approval,
      approval_id,
      guard: approval.guard ?? randomId(),
      version: approval.version ?? 1,
      created_at_unix_ms: created,
      expires_at_unix_ms: expiresAt === undefined ? created + ttlMs : expiresAt,
    }
    return registerEntry({
      item,
      request: request ?? {},
      signal: callerSignal,
      next,
      delay: Math.min(Math.max(0, item.expires_at_unix_ms - created), 2_147_483_647),
    })
  }

  function close() {
    closed = true
    for (const entry of [...pending.values()]) finish(entry, 'cancelled', 'unavailable', null)
    for (const [id, subscription] of [...subscriptions]) unsubscribe({ subscription_id: id }, subscription.client)
  }

  function hasPending(sessionId) {
    const target = String(sessionId)
    for (const entry of pending.values()) {
      if (entry.item.session_id === target) return true
    }
    return false
  }

  return {
    requestApproval,
    hold,
    hasPending,
    close,
    methods: {
      'approval.list': list,
      'approval.subscribe': subscribe,
      'approval.unsubscribe': unsubscribe,
      'approval.decide': decide,
    },
  }
}
