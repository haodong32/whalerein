/**
 * Event-sourced and list-hydrated approvals for OpenCode v2.
 *
 * OpenCode v2 emits `permission.asked` / `permission.replied` on the event
 * stream and exposes `ctx.permission.list({ sessionID })` and
 * `ctx.permission.reply({ sessionID, requestID, decision })` (`once` |
 * `always` | `reject`). Each pending permission becomes one held item in the
 * kit arbiter; the arbiter owns listing, subscriptions, `guard`/`version` CAS,
 * expiry and the single-winner race between a remote `approval.decide` and a
 * local UI answer.
 */

import { ERROR, rpcError } from '@whalerein/app-server-kit'

import { approvalFromPermission } from './normalize.js'

const REPLIES = Object.freeze({
  once: 'allowed-once',
  always: 'allowed-always',
  reject: 'rejected',
})

/**
 * Create the approval bridge for one plugin instance.
 *
 * @param {object} options
 * @param {object} options.client wrapped OpenCode v2 client
 * @param {object} options.arbiter kit approval arbiter (`createApprovalArbiter`)
 * @param {() => number} [options.now] clock, injectable for tests
 */
export function createApprovals({ client, arbiter, now = Date.now } = {}) {
  if (!arbiter || typeof arbiter.hold !== 'function') throw new TypeError('OpenCode approvals require the kit arbiter hold API')
  if (!client || typeof client.permissionReply !== 'function') throw new TypeError('OpenCode approvals require the OpenCode client')
  const held = new Map()

  function reply(nativeId, sessionId, decision) {
    // The decision is already final; a native reply failure cannot be undone.
    void client.permissionReply(sessionId, nativeId, decision).catch(() => {})
  }

  function settle(nativeId, outcome) {
    const entry = held.get(nativeId)
    held.delete(nativeId)
    if (!entry || (entry.locallyAnswered === true && entry.remoteWon !== true)) return
    if (outcome === 'allowed-always') reply(nativeId, entry.sessionId, 'always')
    else if (outcome === 'allowed-once') reply(nativeId, entry.sessionId, 'once')
    else if (outcome === 'rejected') reply(nativeId, entry.sessionId, 'reject')
  }

  /**
   * Register one `Permission.Request` payload. Returns the created item (or
   * `null` when malformed, duplicate, or rejected by arbiter capacity).
   */
  function asked(payload) {
    const approval = approvalFromPermission(payload, { now })
    if (!approval) return null
    if (held.has(approval.approval_id)) return null
    const entry = { sessionId: approval.session_id, locallyAnswered: false, remoteWon: false, resolveLocal: undefined }
    const localAnswer = new Promise(resolve => { entry.resolveLocal = resolve })
    held.set(approval.approval_id, entry)
    let pending
    try {
      pending = arbiter.hold({ approval, next: () => localAnswer })
    } catch {
      held.delete(approval.approval_id)
      return null
    }
    const registered = arbiter.methods['approval.list']({ session_id: approval.session_id })
      .items.some(item => item.approval_id === approval.approval_id)
    if (!registered) {
      held.delete(approval.approval_id)
      entry.resolveLocal?.('cancelled')
      return null
    }
    entry.settled = pending.then(outcome => settle(approval.approval_id, outcome)).catch(() => {
      held.delete(approval.approval_id)
    })
    return approval
  }

  /**
   * Reconcile a session's held approvals with the native `permission.list`
   * snapshot: add permissions discovered natively and retire held entries the
   * native list no longer contains (resolved by another native UI or before
   * the event stream was attached).
   *
   * Only entries held before the native read is issued are eligible for
   * retirement. A `permission.asked` event that arrives while the list call is
   * in flight is not part of the snapshot and must survive; a failed or
   * malformed native read never retires anything.
   */
  async function hydrate(sessionId) {
    if (typeof client.permissionList !== 'function' || typeof sessionId !== 'string' || sessionId.length === 0) {
      return 0
    }
    const before = new Map()
    for (const [nativeId, entry] of held) {
      if (entry.sessionId === sessionId && entry.locallyAnswered !== true && entry.remoteWon !== true) {
        before.set(nativeId, entry)
      }
    }
    let items
    try {
      items = await client.permissionList(sessionId)
    } catch {
      return 0
    }
    if (!Array.isArray(items)) return 0
    let added = 0
    const activeIds = new Set()
    for (const item of items) {
      const approvalId = typeof item?.id === 'string' && item.id.length > 0 ? item.id : undefined
      if (approvalId) activeIds.add(approvalId)
      if (asked(item)) added += 1
    }
    const retired = []
    for (const [nativeId, snapshotEntry] of before) {
      if (activeIds.has(nativeId)) continue
      // The entry must still be the exact one observed before the await: an
      // entry replaced or retired concurrently already has newer state.
      if (held.get(nativeId) !== snapshotEntry) continue
      if (snapshotEntry.locallyAnswered === true || snapshotEntry.remoteWon === true) continue
      // Resolve the arbiter locally as a cancellation; the permission is gone
      // natively, so no `permission.reply` is posted.
      snapshotEntry.locallyAnswered = true
      snapshotEntry.resolveLocal?.('cancelled')
      if (snapshotEntry.settled) retired.push(snapshotEntry.settled)
    }
    // Wait until the arbiter has actually released retired entries so callers
    // observe a consistent pending inventory as soon as hydrate resolves.
    if (retired.length > 0) await Promise.allSettled(retired)
    return added
  }

  /**
   * Resolve a held item from a native `permission.replied` event. Replies sent
   * by this plugin are ignored because `remoteWon` is already set.
   */
  function replied(payload) {
    const nativeId = typeof payload?.requestID === 'string' ? payload.requestID : ''
    const entry = held.get(nativeId)
    if (!entry || entry.locallyAnswered === true || entry.remoteWon === true) return false
    const outcome = REPLIES[payload.reply] ?? 'rejected'
    entry.locallyAnswered = true
    entry.resolveLocal?.(outcome)
    return true
  }

  /** Close every pending approval of one session as a local cancellation. */
  function closeSession(sessionId) {
    let closed = false
    for (const entry of held.values()) {
      if (entry.sessionId !== sessionId || entry.locallyAnswered === true || entry.remoteWon === true) continue
      entry.locallyAnswered = true
      entry.resolveLocal?.('cancelled')
      closed = true
    }
    return closed
  }

  function hasPending(sessionId) {
    return arbiter.hasPending(sessionId)
  }

  /** Session IDs that currently have a held approval (for gap reconciliation). */
  function pendingSessions() {
    const sessions = new Set()
    for (const entry of held.values()) sessions.add(entry.sessionId)
    return sessions
  }

  function close() {
    for (const entry of held.values()) entry.resolveLocal?.('cancelled')
    held.clear()
    arbiter.close()
  }

  function decide(params) {
    const result = arbiter.methods['approval.decide'](params)
    if (result?.outcome === 'confirmed') {
      const entry = held.get(params?.approval_id)
      if (entry) entry.remoteWon = true
    }
    return result
  }

  const methods = {
    ...arbiter.methods,
    'approval.decide': decide,
  }

  return {
    asked,
    hydrate,
    replied,
    closeSession,
    hasPending,
    pendingSessions,
    decide,
    close,
    methods,
  }
}

export { ERROR, rpcError }
