/**
 * Event-sourced approvals for OpenCode.
 *
 * OpenCode 1.19.6 has no permission list endpoint and its declared
 * `permission.ask` plugin hook is not wired, so pending approvals are only
 * observable on the runtime event stream plus the native reply endpoint. Each
 * `permission.asked` becomes one held item in the kit arbiter; the arbiter owns
 * listing, subscriptions, `guard`/`version` CAS, expiry and the single-winner
 * race between a remote `approval.decide` and a local TUI answer. This module
 * owns the native lifecycle:
 *
 * - a remote decision is posted to the native reply endpoint *after* the kit has
 *   claimed the winner, so a second decision can only observe
 *   `already_resolved`;
 * - `permission.replied` resolves the local waiter (winner `local`) for replies
 *   the plugin did not send;
 * - turn idle/abort closes a still-pending item as a local `cancelled` terminal
 *   event (the kit has no product-driven expiry hook; clients gate on `kind`).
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
 * @param {object} options.client wrapped OpenCode client
 * @param {object} options.arbiter kit approval arbiter (`createApprovalArbiter`)
 * @param {() => number} [options.now] clock, injectable for tests
 */
export function createApprovals({ client, arbiter, now = Date.now } = {}) {
  if (!arbiter || typeof arbiter.hold !== 'function') throw new TypeError('OpenCode approvals require the kit arbiter hold API')
  if (!client || typeof client.replyPermission !== 'function') throw new TypeError('OpenCode approvals require the OpenCode client')
  const held = new Map()

  function reply(nativeId, sessionId, response) {
    // The decision is already final; a native reply failure cannot be undone.
    // Swallow it rather than fabricating a second outcome.
    void client.replyPermission(sessionId, nativeId, response).catch(() => {})
  }

  function settle(nativeId, outcome) {
    const entry = held.get(nativeId)
    held.delete(nativeId)
    if (!entry || (entry.locallyAnswered === true && entry.remoteWon !== true)) return
    if (outcome === 'allowed-once' || outcome === 'allowed-always') reply(nativeId, entry.sessionId, 'once')
    else if (outcome === 'rejected') reply(nativeId, entry.sessionId, 'reject')
    // `cancelled`/`unavailable` are local/expiry terminations with no native post.
  }

  /**
   * Register one `permission.asked` payload. Returns the created item (or
   * `null` when the payload is malformed or the id is already known); the
   * caller reports the inventory change.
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
    void pending.then(outcome => settle(approval.approval_id, outcome)).catch(() => {
      held.delete(approval.approval_id)
    })
    return approval
  }

  /**
   * Resolve a held item from a native `permission.replied` event. A reply the
   * plugin itself posted arrives after the kit already settled the item, so it
   * is ignored; any other reply is the local TUI winning.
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

  /**
   * Close every pending approval of one session as a local cancellation. Used
   * when a turn goes idle or aborts: the native request can no longer be
   * answered and the kit has no product-driven expiry hook.
   */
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
    replied,
    closeSession,
    hasPending,
    decide,
    close,
    methods,
  }
}

export { ERROR, rpcError }
