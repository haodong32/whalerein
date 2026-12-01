// Memory-only Host attachment handle ownership.
//
// One Source iterator exists per open handle. A handle is bound to the
// authenticated Host, device, channel, session and occurrence. Nothing here is
// persisted: no transfer id, byte or plaintext metadata enters StateStore, an
// outbox or a command journal.
import { randomBytes } from 'node:crypto'
import { AdapterError, isErrorCode } from '../errors.js'
import { validateAttachmentMetadata, validateAttachmentPolicy } from '../contracts/source.js'
import { validateId } from '../contracts/ids.js'
import { DEFAULT_ENVELOPE_BYTES, DEFAULT_TRANSPORT_PROFILE, transportProfileBudget } from '../contracts/transport.js'
import {
  RESULT_ENVELOPE_OVERHEAD_BYTES,
  RESULT_FRAMING_OVERHEAD_BYTES,
  defaultAttachmentPolicy,
  effectiveChunkBytes,
  minPositive,
  safeSuggestion,
} from './reader.js'

const ACTIVE_MULTIPLIER = 4

function isPositive(value) {
  return Number.isSafeInteger(value) && value > 0
}

function isCount(value) {
  return Number.isSafeInteger(value) && value >= 0
}

function validId(kind, value) {
  return typeof value === 'string' && validateId(kind, value).ok
}

function wireCode(error) {
  return isErrorCode(error?.code) ? error.code : 'internal'
}

function abortCode(signal, fallback = 'unavailable') {
  const reason = signal?.reason
  if (reason === 'expired') return 'expired'
  if (reason === 'revoked') return 'forbidden'
  if (reason === 'channel_closed' || reason === 'channel_replaced') return 'unavailable'
  if (reason === 'host_stop') return 'unavailable'
  return fallback
}

function boundedBytes(value, limit) {
  let result = ''
  for (const character of value) {
    if (Buffer.byteLength(result + character, 'utf8') > limit) break
    result += character
  }
  return result
}

export class AttachmentService {
  #transfers = new Map()
  #deviceTransfers = new Map()
  #channelTransfers = new Map()
  #deviceReserved = new Map()
  #maxActive

  /**
   * @param {object} options
   * @param {string} options.hostId
   * @param {import('../contracts/source.js').SourceAdapter} options.adapter
   * @param {object} [options.security] SecurityManager-like channel authority.
   * @param {object} [options.store] state store for revocation evidence.
   * @param {object} [options.logger] redacted diagnostics sink.
   * @param {() => number} [options.now]
   * @param {object} [options.policy] Host attachment policy overrides.
   * @param {string|object} [options.transportProfile] packaged profile or budget.
   * @param {number} [options.envelopeBytes] local logical envelope ceiling.
   * @param {number} [options.maxActive] global active-transfer ceiling.
   * @param {boolean} [options.timers] arm idle/deadline timers (default true).
   */
  constructor({
    hostId,
    adapter,
    security = null,
    store = null,
    logger = null,
    now = Date.now,
    policy = null,
    transportProfile = DEFAULT_TRANSPORT_PROFILE,
    envelopeBytes = 0,
    maxActive = 0,
    timers = true,
  }) {
    this.hostId = hostId
    this.adapter = adapter
    this.security = security
    this.store = store
    this.logger = logger
    this.now = now
    this.timers = timers
    let profileBudget = null
    if (transportProfile && typeof transportProfile === 'object'
      && Number.isSafeInteger(transportProfile.envelope_bytes)) {
      profileBudget = transportProfile
    } else {
      try {
        const profile = typeof transportProfile === 'string' ? transportProfile : DEFAULT_TRANSPORT_PROFILE
        profileBudget = transportProfileBudget(profile)
      } catch {
        profileBudget = null
      }
    }
    const base = profileBudget
      ? defaultAttachmentPolicy({
        packetBytes: profileBudget.packet_bytes,
        bulkConcurrency: profileBudget.bulk_concurrency ?? 4,
        transferTimeoutMs: profileBudget.transfer_timeout_ms ?? 120000,
      })
      : {
        max_total_bytes: 0,
        max_chunk_bytes: 65536,
        max_concurrent: 4,
        idle_timeout_ms: 120000,
        overall_timeout_ms: 120000,
      }
    const overrides = {}
    for (const [key, value] of Object.entries(policy ?? {})) {
      if (value !== undefined && value !== null) overrides[key] = value
    }
    this.policy = validateAttachmentPolicy({ ...base, ...overrides })
    const configuredEnvelope = isPositive(envelopeBytes)
      ? envelopeBytes
      : (profileBudget?.envelope_bytes ?? DEFAULT_ENVELOPE_BYTES)
    this.envelopeBytes = Math.min(configuredEnvelope, DEFAULT_ENVELOPE_BYTES)
    this.#maxActive = isPositive(maxActive)
      ? maxActive
      : this.policy.max_concurrent * ACTIVE_MULTIPLIER
  }

  /** Redacted operational summary; safe for `diagnostics()`. */
  describe() {
    let reservedBytes = 0
    for (const value of this.#deviceReserved.values()) reservedBytes += value
    return {
      active: this.#transfers.size,
      handles: this.#transfers.size,
      devices: this.#deviceTransfers.size,
      reservedBytes,
      bufferedBytes: 0,
      maxActive: this.#maxActive,
    }
  }

  /** The one public transfer inventory; tests and diagnostics only. */
  get activeTransfers() {
    return this.#transfers.size
  }

  #log(level, event, fields) {
    try { this.logger?.[level]?.(event, fields) } catch { /* diagnostics never fail a transfer */ }
  }

  #authorize({ deviceId, channelId, hostId }) {
    if (hostId !== undefined && hostId !== '' && hostId !== this.hostId) {
      throw new AdapterError('forbidden')
    }
    if (!validId('device_id', deviceId) || !validId('channel_id', channelId)) {
      throw new AdapterError('invalid_argument')
    }
    if (this.security) {
      const channel = this.security.getChannel(channelId)
      if (!channel) throw new AdapterError('unauthorized')
      if (channel.deviceId !== deviceId) throw new AdapterError('forbidden')
    }
    let revoked = false
    try { revoked = Boolean(this.store?.isRevoked?.(deviceId)) }
    catch { revoked = true }
    if (revoked) throw new AdapterError('forbidden')
  }

  #receiverEnvelope(channelId) {
    const receive = this.security?.getChannelReceive?.(channelId)
    const value = receive?.budget?.envelope_bytes
    return isPositive(value) ? value : 0
  }

  #requestResultBound(request) {
    const declared = request?.transport?.result_max_bytes
    if (declared === undefined || declared === null || declared === 0 || declared === '0') return 0
    const value = Number(declared)
    if (!isPositive(value)) throw new AdapterError('invalid_argument')
    return value
  }

  #chunkCeiling(maxChunkBytes, request, channelId) {
    const envelope = minPositive(this.envelopeBytes, this.#receiverEnvelope(channelId))
    const resultMaxBytes = this.#requestResultBound(request)
    return effectiveChunkBytes({ maxChunkBytes, resultMaxBytes, envelopeBytes: envelope })
  }

  #effectivePolicy(adapterPolicy, request, channelId) {
    const host = this.policy
    const maxTotal = minPositive(adapterPolicy.max_total_bytes, host.max_total_bytes)
    let maxChunk = minPositive(adapterPolicy.max_chunk_bytes, host.max_chunk_bytes)
      || host.max_chunk_bytes
    if (maxTotal > 0) maxChunk = Math.min(maxChunk, maxTotal)
    maxChunk = Math.min(0xffffffff, this.#chunkCeiling(maxChunk, request, channelId))
    if (maxChunk < 1) throw new AdapterError('payload_too_large')
    return validateAttachmentPolicy({
      max_total_bytes: maxTotal,
      max_chunk_bytes: maxChunk,
      max_concurrent: Math.min(0xffffffff, minPositive(adapterPolicy.max_concurrent, host.max_concurrent) || 1),
      idle_timeout_ms: Math.min(0xffffffff, minPositive(adapterPolicy.idle_timeout_ms, host.idle_timeout_ms) || host.idle_timeout_ms),
      overall_timeout_ms: Math.min(0xffffffff, minPositive(adapterPolicy.overall_timeout_ms, host.overall_timeout_ms) || host.overall_timeout_ms),
    })
  }

  #readerFor(opened) {
    const reader = opened?.reader
    if (!reader || typeof reader.read !== 'function') return null
    return (options) => reader.close?.(options)
  }

  #count(map, key) {
    return map.get(key)?.size ?? 0
  }

  #add(map, key, transferId) {
    let set = map.get(key)
    if (!set) { set = new Set(); map.set(key, set) }
    set.add(transferId)
  }

  #remove(map, key, transferId) {
    const set = map.get(key)
    if (!set) return
    set.delete(transferId)
    if (set.size === 0) map.delete(key)
  }

  #admit({ deviceId, channelId, size, policy }) {
    if (this.#count(this.#deviceTransfers, deviceId) >= policy.max_concurrent) {
      throw new AdapterError('rate_limited')
    }
    if (this.#count(this.#channelTransfers, channelId) >= policy.max_concurrent) {
      throw new AdapterError('rate_limited')
    }
    if (this.activeTransfers >= this.#maxActive) throw new AdapterError('rate_limited')
    const reserved = this.#deviceReserved.get(deviceId) ?? 0
    const limit = policy.max_total_bytes > 0 ? policy.max_total_bytes : Infinity
    if (reserved + size > limit) throw new AdapterError('rate_limited')
  }

  #register(transfer) {
    this.#transfers.set(transfer.transferId, transfer)
    this.#add(this.#deviceTransfers, transfer.deviceId, transfer.transferId)
    this.#add(this.#channelTransfers, transfer.channelId, transfer.transferId)
    if (transfer.size > 0) {
      this.#deviceReserved.set(transfer.deviceId, (this.#deviceReserved.get(transfer.deviceId) ?? 0) + transfer.size)
    }
  }

  // Release the concurrency slot, channel slot and declaration reservation
  // while optionally keeping the handle for the one idempotent final retry.
  #releaseResources(transfer) {
    if (transfer.resourcesReleased) return
    transfer.resourcesReleased = true
    this.#remove(this.#deviceTransfers, transfer.deviceId, transfer.transferId)
    this.#remove(this.#channelTransfers, transfer.channelId, transfer.transferId)
    if (transfer.size > 0) {
      const remaining = (this.#deviceReserved.get(transfer.deviceId) ?? 0) - transfer.size
      if (remaining > 0) this.#deviceReserved.set(transfer.deviceId, remaining)
      else this.#deviceReserved.delete(transfer.deviceId)
    }
  }

  #detach(transfer) {
    this.#transfers.delete(transfer.transferId)
  }

  #retire(transfer, { reason, code = 'not_found', cancel = true }) {
    if (transfer.disposed) return
    transfer.disposed = true
    this.#clearTimers(transfer)
    this.#releaseResources(transfer)
    this.#detach(transfer)
    const closing = this.#closeReader(transfer, { cancel })
    transfer.controller.abort(reason)
    this.#log('info', 'attachment_cleanup', {
      stage: 'cleanup', transfer: transfer.transferId, reason,
      ...(code !== 'not_found' ? { code } : {}),
    })
    return closing
  }

  async #closeReader(transfer, { cancel }) {
    const close = transfer.reader
    transfer.reader = null
    if (!close) return
    try { await close({ cancel }) } catch { /* contained */ }
  }

  #clearTimers(transfer) {
    if (transfer.idleTimer) { clearTimeout(transfer.idleTimer); transfer.idleTimer = null }
    if (transfer.deadlineTimer) { clearTimeout(transfer.deadlineTimer); transfer.deadlineTimer = null }
  }

  #armIdle(transfer) {
    if (!this.timers || transfer.disposed) return
    if (transfer.idleTimer) clearTimeout(transfer.idleTimer)
    const delay = Math.max(1, transfer.idleAt - this.now())
    transfer.idleTimer = setTimeout(() => {
      transfer.idleTimer = null
      if (transfer.disposed) return
      if (this.now() < transfer.idleAt) { this.#armIdle(transfer); return }
      this.#retire(transfer, { reason: 'idle', code: 'expired' })
    }, Math.min(delay, 2147483647))
    transfer.idleTimer.unref?.()
  }

  #armDeadline(transfer) {
    if (!this.timers || transfer.disposed) return
    if (transfer.deadlineTimer) clearTimeout(transfer.deadlineTimer)
    const delay = Math.max(1, transfer.deadline - this.now())
    transfer.deadlineTimer = setTimeout(() => {
      transfer.deadlineTimer = null
      if (transfer.disposed) return
      if (this.now() < transfer.deadline) { this.#armDeadline(transfer); return }
      this.#retire(transfer, { reason: 'deadline', code: 'expired' })
    }, Math.min(delay, 2147483647))
    transfer.deadlineTimer.unref?.()
  }

  /** Expire idle/deadline handles. Safe to call from a timer or a test. */
  sweep() {
    const now = this.now()
    let expired = 0
    for (const transfer of [...this.#transfers.values()]) {
      if (transfer.disposed) continue
      if (now >= transfer.deadline) { this.#retire(transfer, { reason: 'deadline', code: 'expired' }); expired++ }
      else if (now >= transfer.idleAt) { this.#retire(transfer, { reason: 'idle', code: 'expired' }); expired++ }
    }
    if (expired > 0) this.#log('info', 'attachment_sweep', { stage: 'cleanup', count: expired })
    return expired
  }

  /**
   * Resolve an authorized occurrence through the Source seam, then reserve a
   * short-lived transfer. No native byte is read here.
   */
  async open({ request = {}, deviceId, channelId, sessionId, attachmentRef, signal } = {}) {
    const device = deviceId ?? request.device_id
    const channel = channelId ?? request.channel_id
    const trace = request.trace_id
    let opened = null
    let reader = null
    try {
      this.#authorize({ deviceId: device, channelId: channel, hostId: request.host_id })
      if (!validId('session_id', sessionId)) throw new AdapterError('invalid_argument')
      if (!validId('attachment_ref', attachmentRef)) throw new AdapterError('invalid_argument')
      if (!this.adapter || typeof this.adapter.openAttachment !== 'function') {
        throw new AdapterError('unsupported_capability')
      }
      if (signal?.aborted) throw new AdapterError(abortCode(signal))
      if (typeof this.adapter.getSession === 'function') {
        const target = await this.adapter.getSession(sessionId, { signal })
        if (signal?.aborted) throw new AdapterError(abortCode(signal))
        if (!target || target.sessionId !== sessionId) throw new AdapterError('not_found')
        this.#authorize({ deviceId: device, channelId: channel })
      }
      opened = await this.adapter.openAttachment(sessionId, attachmentRef, { signal })
      if (signal?.aborted) throw new AdapterError(abortCode(signal))
      this.#authorize({ deviceId: device, channelId: channel })
      const attachment = opened?.attachment
      if (!attachment || typeof attachment !== 'object') throw new AdapterError('not_found')
      if (attachment.available === false) throw new AdapterError('not_found')
      if (attachment.attachment_ref !== undefined && attachment.attachment_ref !== attachmentRef) {
        throw new AdapterError('forbidden')
      }
      const scope = attachment.session ?? {}
      if (scope.host_id !== undefined && scope.host_id !== this.hostId) throw new AdapterError('forbidden')
      if (scope.session_id !== undefined && scope.session_id !== sessionId) throw new AdapterError('forbidden')
      if (!isCount(attachment.size)) throw new AdapterError('invalid_argument')
      const rawPolicy = opened.policy ?? attachment.policy
      const adapterPolicy = validateAttachmentPolicy({ ...this.policy, ...(rawPolicy ?? {}) })
      const policy = this.#effectivePolicy(adapterPolicy, request, channel)
      if (policy.max_total_bytes > 0 && attachment.size > policy.max_total_bytes) {
        throw new AdapterError('payload_too_large')
      }
      reader = this.#readerFor(opened)
      if (!reader) throw new AdapterError('unsupported_capability')
      this.#admit({ deviceId: device, channelId: channel, size: attachment.size, policy })
      const now = this.now()
      const transfer = {
        transferId: randomBytes(16).toString('hex'),
        hostId: this.hostId,
        deviceId: device,
        channelId: channel,
        sessionId,
        attachmentRef,
        requestId: request.request_id ?? '',
        traceId: trace,
        mediaType: boundedBytes(
          typeof attachment.media_type === 'string' && attachment.media_type !== ''
            ? attachment.media_type
            : 'application/octet-stream',
          256,
        ),
        name: safeSuggestion(attachment.name),
        size: attachment.size,
        policy,
        reader,
        disposed: false,
        resourcesReleased: false,
        controller: new AbortController(),
        idleAt: now + policy.idle_timeout_ms,
        deadline: now + policy.overall_timeout_ms,
        idleTimer: null,
        deadlineTimer: null,
      }
      const metadata = validateAttachmentMetadata({
        session: { host_id: this.hostId, session_id: sessionId },
        attachment_ref: attachmentRef,
        media_type: transfer.mediaType,
        ...(transfer.name ? { name: transfer.name } : {}),
        size: transfer.size,
        policy,
        transfer_id: transfer.transferId,
        expires_at_unix_ms: transfer.deadline,
      })
      this.#register(transfer)
      this.#armIdle(transfer)
      this.#armDeadline(transfer)
      this.#log('info', 'attachment_open', {
        stage: 'admit', transfer: transfer.transferId, request: transfer.requestId, trace,
        device, channel, bytes: transfer.size, limit: policy.max_total_bytes,
      })
      return metadata
    } catch (error) {
      if (reader) await reader({ cancel: true })
      else if (opened?.reader && typeof opened.reader.close === 'function') {
        try { await opened.reader.close({ cancel: true }) } catch { /* contained */ }
      }
      const code = wireCode(error)
      this.#log('warn', 'attachment_open_rejected', {
        stage: 'open', code, request: request.request_id, trace, device, channel,
      })
      throw error instanceof AdapterError ? error : new AdapterError(code)
    }
  }

  /** Channel loss disposes every transfer bound to that exact channel. */
  cancelChannel(deviceId, channelId, reason = 'channel_closed') {
    let count = 0
    for (const transfer of [...this.#transfers.values()]) {
      if (transfer.deviceId !== deviceId || transfer.channelId !== channelId) continue
      this.#retire(transfer, { reason, code: reason === 'revoked' ? 'forbidden' : 'unavailable' })
      count++
    }
    if (count > 0) this.#log('info', 'attachment_channel_closed', { stage: 'cleanup', device: deviceId, channel: channelId, count })
    return count
  }

  /** A revoked Device loses every transfer immediately. */
  revokeDevice(deviceId) {
    let count = 0
    for (const transfer of [...this.#transfers.values()]) {
      if (transfer.deviceId !== deviceId) continue
      this.#retire(transfer, { reason: 'revoked', code: 'forbidden' })
      count++
    }
    if (count > 0) this.#log('info', 'attachment_device_revoked', { stage: 'cleanup', device: deviceId, count })
    return count
  }

  /** Host stop / reload disposes every active iterator. */
  disposeAll(reason = 'host_stop') {
    const count = this.#transfers.size
    for (const transfer of [...this.#transfers.values()]) {
      this.#retire(transfer, { reason, code: 'unavailable' })
    }
    return count
  }
}

export { RESULT_ENVELOPE_OVERHEAD_BYTES, RESULT_FRAMING_OVERHEAD_BYTES }
