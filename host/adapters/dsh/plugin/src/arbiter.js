// Phone/local approval arbitration for exactly one DSH waterfall.
//
// The plugin is prepended to DSH's `approval/request` waterfall. It starts the
// remaining local answerers with `next()` and races them against a phone
// decision. The first valid settlement wins; the loser can never claim success
// and never submits a second native decision. Receipts are scoped to the exact
// request, guard, version and plugin incarnation.

import { createHash, randomBytes, randomUUID } from 'node:crypto'
import { BRIDGE_HMAC_DOMAIN, DEFAULT_APPROVAL_TTL_MS, RECENT_RECEIPT_LIMIT } from './constants.js'

const APPROVE = 'allowed-once'
const REJECT = 'rejected'
const CANCELLED = 'cancelled'
const UNAVAILABLE = 'unavailable'

export function createArbiter({
  instanceId,
  now = Date.now,
  ttlMs = DEFAULT_APPROVAL_TTL_MS,
  randomId = () => randomUUID(),
  onChange = () => {},
} = {}) {
  if (typeof instanceId !== 'string' || instanceId === '') throw new Error('arbiter requires an instance id')
  const pending = new Map()
  const recent = new Map()

  function guardFor({ nativeId, sessionId, toolName, callId, reason, version, expiresAt }) {
    return createHash('sha256')
      .update(
        `${BRIDGE_HMAC_DOMAIN}|approval|${instanceId}|${nativeId}|${sessionId}|${toolName}|${callId}|${reason}|${version}|${expiresAt}`,
      )
      .digest('hex')
  }

  function receipt(entry, winner, decision, settledAt) {
    return {
      native_id: entry.notice.native_id,
      decision,
      winner,
      settled_at_unix_ms: settledAt,
      request_version: entry.notice.version,
      request_guard: entry.notice.native_guard,
      plugin_instance: instanceId,
      audit_id: entry.auditId ?? null,
      receipt_id: randomId(),
    }
  }

  function remember(entry) {
    recent.set(entry.notice.native_id, {
      receipt: entry.receipt,
      guard: entry.notice.native_guard,
      version: entry.notice.version,
      settledAt: entry.settledAt,
    })
    while (recent.size > RECENT_RECEIPT_LIMIT) {
      const oldest = recent.keys().next().value
      recent.delete(oldest)
    }
  }

  function finish(entry, winner, outcome, decision) {
    if (entry.settled) return entry.settlement
    entry.settled = true
    entry.settledAt = now()
    entry.outcome = outcome
    entry.receipt = receipt(entry, winner, decision, entry.settledAt)
    pending.delete(entry.notice.native_id)
    remember(entry)
    entry.resolveSettlement({ outcome, receipt: entry.receipt })
    onChange('approval_resolved', { native_id: entry.notice.native_id, winner })
    return entry.settlement
  }

  function createEntry({ sessionId, toolName, callId = '', reason = '', turn = null, auditId = null }) {
    const nativeId = randomId()
    const version = 1
    const expiresAt = now() + ttlMs
    const notice = {
      native_id: nativeId,
      session_id: sessionId,
      turn,
      tool_name: toolName,
      call_id: callId,
      reason,
      version,
      expires_at_unix_ms: expiresAt,
    }
    notice.native_guard = guardFor({
      nativeId,
      sessionId,
      toolName,
      callId,
      reason,
      version,
      expiresAt,
    })
    let resolvePhone
    let resolveSettlement
    const phone = new Promise((resolve) => {
      resolvePhone = resolve
    })
    const settlement = new Promise((resolve) => {
      resolveSettlement = resolve
    })
    const entry = {
      notice,
      auditId: typeof auditId === 'string' && auditId !== '' ? auditId : null,
      settled: false,
      settledAt: 0,
      receipt: null,
      outcome: null,
      phoneDecision: null,
      phoneResolved: false,
      expired: false,
      localUnavailable: false,
      resolveSettlement,
      settlement,
      phone,
      resolvePhone,
    }
    pending.set(nativeId, entry)
    onChange('approval_requested', notice)
    return entry
  }

  /**
   * Race the remaining local answerers against a phone decision.
   * @returns {{outcome: string, receipt: object}} exactly one settlement.
   */
  async function race(entry, localPromise) {
    const local = Promise.resolve(localPromise).then(
      (outcome) => ({ kind: 'local', outcome }),
      () => ({ kind: 'unavailable' }),
    )
    let localResult = null
    let expirySeen = false
    while (!entry.settled) {
      const remaining = Math.max(0, entry.notice.expires_at_unix_ms - now())
      const expiry = new Promise((resolve) => {
        const timer = setTimeout(() => resolve({ kind: 'expiry' }), remaining)
        if (typeof timer.unref === 'function') timer.unref()
      })
      const first = await Promise.race([local, entry.phone, expiry])
      if (entry.settled) break
      if (first.kind === 'local') {
        localResult = first
        entry.resolvePhone({ kind: 'settled' })
        return finish(entry, 'local', first.outcome, decisionOf(first.outcome))
      }
      if (first.kind === 'unavailable') {
        entry.localUnavailable = true
        const next = await Promise.race([entry.phone, expiry])
        if (entry.settled) break
        if (next.kind === 'phone') {
          return finish(entry, 'phone', outcomeOf(next.decision), next.decision)
        }
        // No local answerer and no phone decision: fail closed as unavailable.
        expirySeen = true
        return finish(entry, 'local', UNAVAILABLE, REJECT)
      }
      if (first.kind === 'phone') {
        return finish(entry, 'phone', outcomeOf(first.decision), first.decision)
      }
      // Phone window expired. The local answerer may still decide; a late phone
      // decision is refused without touching this waterfall.
      if (!entry.expired) {
        entry.expired = true
        onChange('approval_expired', { native_id: entry.notice.native_id })
      }
      expirySeen = true
      const next = await Promise.race([
        local,
        entry.settlement.then((value) => ({ kind: 'settled', value })),
      ])
      if (entry.settled) break
      if (next.kind === 'local') {
        return finish(entry, 'local', next.outcome, decisionOf(next.outcome))
      }
      return next.value
    }
    void expirySeen
    void localResult
    return entry.settlement
  }

  /**
   * Submit one phone decision for an exact request. Resolves only after the
   * waterfall settles, with a scoped receipt describing who actually won.
   */
  async function decide({ nativeId, guard, version, decision }) {
    const entry = pending.get(nativeId)
    if (!entry) {
      const remembered = recent.get(nativeId)
      if (remembered && remembered.guard === guard && remembered.version === version) {
        return { outcome: 'already_resolved', receipt: remembered.receipt }
      }
      return {
        outcome: 'unknown',
        detail: 'approval was not pending for this bridge',
      }
    }
    if (guard !== entry.notice.native_guard || version !== entry.notice.version) {
      return {
        outcome: 'guard_changed',
        receipt: receipt(entry, 'guard_changed', decision, now()),
      }
    }
    if (now() >= entry.notice.expires_at_unix_ms) {
      entry.expired = true
      return {
        outcome: 'expired',
        receipt: receipt(entry, 'expired', decision, now()),
      }
    }
    if (entry.phoneDecision !== null) {
      return {
        outcome: 'already_resolved',
        receipt: receipt(entry, 'duplicate', entry.phoneDecision, now()),
      }
    }
    entry.phoneDecision = decision
    entry.resolvePhone({ kind: 'phone', decision })
    const settled = await entry.settlement
    if (settled.receipt.winner === 'phone') {
      return { outcome: 'confirmed', receipt: settled.receipt }
    }
    return { outcome: 'already_resolved', receipt: settled.receipt }
  }

  function cancel(nativeId) {
    const entry = pending.get(nativeId)
    if (!entry || entry.settled) return null
    entry.resolvePhone({ kind: 'settled' })
    finish(entry, 'local', CANCELLED, REJECT)
    return entry.receipt
  }

  function list() {
    return [...pending.values()].map((entry) => entry.notice)
  }

  function size() {
    return pending.size
  }

  function close() {
    for (const entry of [...pending.values()]) {
      entry.resolvePhone({ kind: 'settled' })
      finish(entry, 'local', UNAVAILABLE, REJECT)
    }
  }

  return { begin: createEntry, race, decide, cancel, list, size, close }
}

export function outcomeOf(decision) {
  return decision === 'approve' ? APPROVE : REJECT
}

export function decisionOf(outcome) {
  return outcome === APPROVE ? 'approve' : 'reject'
}

export function randomId() {
  return randomBytes(16).toString('hex')
}