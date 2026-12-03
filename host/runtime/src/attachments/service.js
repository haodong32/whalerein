// Memory-only Host attachment handle ownership.
//
// One Source iterator exists per open handle. A handle is bound to the
// authenticated Host, device, channel, session and occurrence. Nothing here is
// persisted: no transfer id, byte or plaintext metadata enters StateStore, an
// outbox or a command journal.
import { createHash, randomBytes } from 'node:crypto'
import { AdapterError, isErrorCode } from '../errors.js'
import { hex, sha256Bytes } from '../security/digest.js'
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
import { AttachmentSpool, attachmentSpoolDirectory, prepareAttachmentSpoolDirectory } from './spool.js'
import { attachmentAad } from './stream.js'

const ACTIVE_MULTIPLIER = 4
// One attachment object lives as long as the metadata that names it. The
// value matches the Rust Hub default and stays well inside Access retention.
const DEFAULT_ATTACHMENT_TTL_MS = 12 * 60 * 60 * 1000
// A cache hit is only safe while the object still has enough Access lifetime
// left to be fetched. The margin matches the Rust Host: re-materialize instead
// of publishing a reference that may expire mid-download.
const CACHE_SAFETY_MARGIN_MS = 5 * 60 * 1000
const OBJECT_CACHE_LIMIT = 1024
const VERIFY_CACHE_LIMIT = 1024
const VERIFY_POSITIVE_TTL_MS = 30 * 1000
const VERIFY_NEGATIVE_TTL_MS = 15 * 1000
const VERIFY_FOUND = 'found'
const VERIFY_MISSING = 'missing'
const VERIFY_MISMATCH = 'mismatch'

/** Normalize the relay verify result without trusting a caller-supplied shape. */
function verifyOutcome(value) {
  const outcome = typeof value === 'string' ? value : value?.outcome
  if (outcome === VERIFY_FOUND) return VERIFY_FOUND
  if (outcome === VERIFY_MISSING) return VERIFY_MISSING
  if (outcome === VERIFY_MISMATCH) return VERIFY_MISMATCH
  throw new AdapterError('internal', 'attachment verify returned an unknown outcome')
}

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
  if (reason === 'expired' || reason === 'idle' || reason === 'deadline') return 'expired'
  if (reason === 'revoked') return 'forbidden'
  if (reason === 'channel_closed' || reason === 'channel_replaced') return 'unavailable'
  if (reason === 'host_stop') return 'unavailable'
  return fallback
}

/**
 * Normalize one source media type once, at the Host boundary.
 *
 * Core rejects an empty value and a cached invalid value would make the
 * attachment permanently undownloadable, so anything outside the DSH token
 * grammar falls back to octet-stream.
 */
function attachmentMediaType(value) {
  if (typeof value !== 'string' || value.length === 0 || value.length > 128) {
    return 'application/octet-stream'
  }
  return /^[A-Za-z0-9/+._-]+$/.test(value) ? value : 'application/octet-stream'
}

export class AttachmentService {
  #transfers = new Map()
  #deviceTransfers = new Map()
  #channelTransfers = new Map()
  #deviceReserved = new Map()
  #maxActive
  // Full cache identity -> entry. The identity contains the Host, conversation
  // session, device, native attachment id, normalized media type, sanitized
  // name and byte length. The occurrence index is only a lookup accelerator:
  // a cache hit cannot re-read those native fields without opening the source,
  // so it maps the stable occurrence tuple to the authoritative full key.
  #objects = new Map()
  #occurrences = new Map()
  // One in-flight materialization per occurrence. Waiters share one native
  // open, spool and upload; a settled flight is never cached as a failure.
  #flights = new Map()
  // Bounded Access verify result cache, keyed by object id.
  #verify = new Map()
  // Conversation scopes this process uploaded an object for, per device. The
  // in-memory set is authoritative for live transfers. When a StateStore is
  // available the same pair is also persisted, so a revocation after a restart
  // can still fence a scope whose objects outlive the process.
  #deviceScopes = new Map()
  #fences = new Set()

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
   * @param {object} [options.relay] relay object client with `uploadFile`,
   *   `verify`, `delete` and `fenceScope`.
   * @param {number} [options.ttlMs] attachment object lifetime (default 12h).
   * @param {string|null} [options.spoolDir] explicit encrypted spool directory.
   * @param {string|null} [options.stateDir] Host state directory; its hash names
   *   the per-Host spool directory under `TMPDIR`.
   * @param {number} [options.objectCacheLimit] bounded object cache entries.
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
    relay = null,
    ttlMs = null,
    spoolDir = null,
    stateDir = null,
    objectCacheLimit = OBJECT_CACHE_LIMIT,
  }) {
    this.hostId = hostId
    this.adapter = adapter
    this.security = security
    this.store = store
    this.logger = logger
    this.now = now
    this.timers = timers
    this.relay = relay
    this.objectCacheLimit = isPositive(objectCacheLimit) ? objectCacheLimit : OBJECT_CACHE_LIMIT
    const envTtl = Number(process.env.WHALEREIN_ATTACHMENT_OBJECT_TTL_MS)
    this.ttlMs = Number.isSafeInteger(ttlMs) && ttlMs > 0
      ? ttlMs
      : (Number.isSafeInteger(envTtl) && envTtl > 0 ? envTtl : DEFAULT_ATTACHMENT_TTL_MS)
    this.spoolDir = typeof spoolDir === 'string' && spoolDir !== ''
      ? spoolDir
      : attachmentSpoolDirectory({ stateDir: stateDir ?? '', hostId })
    // A SIGKILL cannot unlink its spool. Startup owns the per-Host directory,
    // so every leftover is removed before the first open is accepted.
    try {
      const removed = prepareAttachmentSpoolDirectory(this.spoolDir)
      if (removed > 0) this.#log('info', 'attachment_spool_recovered', { stage: 'recovery', count: removed })
    } catch (error) {
      this.#log('warn', 'attachment_spool_unavailable', { stage: 'recovery', code: wireCode(error) })
    }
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
      cached: this.#objects.size,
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

  // The occurrence tuple is stable before the native open. It is only an
  // index into the authoritative cache identity below, which adds the native
  // media type, sanitized display name and byte length.
  #occurrenceKey({ deviceId, sessionId, attachmentRef }) {
    return [this.hostId, sessionId, deviceId, attachmentRef].join('\u0000')
  }

  #identityKey({ sessionId, deviceId, attachmentRef, mediaType, name, size }) {
    const hasher = createHash('sha256')
    for (const part of [this.hostId, sessionId, deviceId, attachmentRef, mediaType, name, String(size)]) {
      const bytes = Buffer.from(part, 'utf8')
      const length = Buffer.alloc(4)
      length.writeUInt32BE(bytes.length)
      hasher.update(length)
      hasher.update(bytes)
    }
    return hasher.digest('hex')
  }

  #cacheUsable(entry) {
    return this.now() < entry.usableUntil && this.now() < entry.metadata.expires_at_unix_ms
  }

  #dropEntry(key) {
    const entry = this.#objects.get(key)
    if (!entry) return false
    this.#objects.delete(key)
    if (this.#occurrences.get(entry.occurrence) === key) this.#occurrences.delete(entry.occurrence)
    this.#verify.delete(entry.objectId)
    return true
  }

  #evictWhere(matches) {
    let removed = 0
    for (const [key, entry] of [...this.#objects]) {
      if (!matches(entry)) continue
      if (this.#dropEntry(key)) removed += 1
    }
    return removed
  }

  #storeObject({ occurrence, metadata, deviceId, sessionId, attachmentRef }) {
    const lifetime = this.ttlMs - CACHE_SAFETY_MARGIN_MS
    if (lifetime <= 0) return false
    const mediaType = attachmentMediaType(metadata.media_type)
    const name = safeSuggestion(metadata.name)
    const key = this.#identityKey({
      sessionId, deviceId, attachmentRef, mediaType, name, size: metadata.size,
    })
    const previous = this.#objects.get(key)
    if (previous) this.#dropEntry(key)
    const earlier = this.#occurrences.get(occurrence)
    if (earlier !== undefined && earlier !== key) this.#dropEntry(earlier)
    while (this.#objects.size >= this.objectCacheLimit) {
      this.#dropEntry(this.#objects.keys().next().value)
    }
    const storedAt = this.now()
    this.#objects.set(key, {
      key,
      occurrence,
      deviceId,
      sessionId,
      attachmentRef,
      objectId: metadata.object.object.object_id,
      metadata: structuredClone(metadata),
      usableUntil: Math.min(storedAt + lifetime, metadata.expires_at_unix_ms),
      storedAt,
    })
    this.#occurrences.set(occurrence, key)
    return true
  }

  #rememberScope(deviceId, sessionId) {
    let scopes = this.#deviceScopes.get(deviceId)
    if (!scopes) { scopes = new Set(); this.#deviceScopes.set(deviceId, scopes) }
    scopes.add(sessionId)
    // Persist before the upload leaves. A revoke that races the commit then
    // sees the scope after a restart too. The store is optional (tests and
    // embedding callers keep the memory-only fallback).
    try {
      this.store?.rememberAttachmentScope?.(deviceId, sessionId, this.now())
    } catch {
      // The live scope set still fences this process; the durable hint is lost.
    }
  }

  // Merge the live index with durable evidence so a restart cannot hide a
  // scope the revoked device used before this process existed.
  #scopesForDevice(deviceId) {
    const scopes = new Set(this.#deviceScopes.get(deviceId) ?? [])
    try {
      for (const scope of this.store?.attachmentScopesForDevice?.(deviceId) ?? []) scopes.add(scope)
    } catch {
      // Durable evidence is best effort; the memory set still applies.
    }
    return scopes
  }

  // A shared scope must stay unfenced: another device may still hold a cache
  // entry there, and a fence would invalidate it as collateral. Only the
  // explicit session-gone path may fence a shared conversation.
  #scopeHasOtherDevice(scope, deviceId) {
    for (const [other, scopes] of this.#deviceScopes) {
      if (other !== deviceId && scopes.has(scope)) return true
    }
    try {
      for (const other of this.store?.attachmentScopesForScope?.(scope) ?? []) {
        if (other !== deviceId) return true
      }
    } catch {
      // Conservatively treat an unreadable index as shared: never over-fence.
      return true
    }
    return false
  }

  #forgetScope(deviceId, sessionId) {
    const scopes = this.#deviceScopes.get(deviceId)
    if (scopes) {
      scopes.delete(sessionId)
      if (scopes.size === 0) this.#deviceScopes.delete(deviceId)
    }
    try {
      this.store?.forgetAttachmentScope?.(deviceId, sessionId)
    } catch {
      // A stale durable row is harmless: it only fences again later.
    }
  }

  #forgetScopeEverywhere(sessionId) {
    for (const [deviceId, scopes] of [...this.#deviceScopes]) {
      scopes.delete(sessionId)
      if (scopes.size === 0) this.#deviceScopes.delete(deviceId)
    }
    try {
      this.store?.forgetAttachmentScopeEverywhere?.(sessionId)
    } catch {
      // The fence below still protects the conversation for this process.
    }
  }

  #verifyTtl(outcome) {
    return outcome === VERIFY_FOUND ? VERIFY_POSITIVE_TTL_MS : VERIFY_NEGATIVE_TTL_MS
  }

  #rememberVerify(objectId, outcome) {
    const now = this.now()
    const ttl = this.#verifyTtl(outcome)
    if (ttl <= 0) return
    for (const [key, entry] of [...this.#verify]) {
      if (entry.expiresAt <= now) this.#verify.delete(key)
    }
    while (this.#verify.size >= VERIFY_CACHE_LIMIT) {
      this.#verify.delete(this.#verify.keys().next().value)
    }
    this.#verify.set(objectId, { outcome, expiresAt: now + ttl, insertedAt: now })
  }

  // A cache hit must prove the Access object is still alive. 404/409 are
  // definitive deaths and self-heal; every other failure is fail-closed, never
  // a stale reference.
  async #verifyObject(objectId, deviceId, signal) {
    const cached = this.#verify.get(objectId)
    if (cached && cached.expiresAt > this.now()) return cached.outcome
    if (cached) this.#verify.delete(objectId)
    let outcome
    try {
      outcome = verifyOutcome(await this.relay.verify(objectId, { deviceId, signal }))
    } catch (error) {
      this.#log('warn', 'attachment_verify_failed', { stage: 'verify', code: wireCode(error) })
      throw new AdapterError('unavailable', 'attachment object verification is unavailable')
    }
    this.#rememberVerify(objectId, outcome)
    return outcome
  }

  async #deleteObject(objectId) {
    if (typeof this.relay?.delete !== 'function') return false
    try {
      await this.relay.delete({ objectId })
      return true
    } catch (error) {
      // Best effort: the local entry is already gone, and the next open
      // re-materializes regardless of Access cleanup.
      this.#log('warn', 'attachment_object_delete_failed', { stage: 'evict', code: wireCode(error) })
      return false
    }
  }

  /** Restamp one cached/fresh metadata for this exact caller. */
  #shapeHit(metadata, { request, channel, sessionId, attachmentRef }) {
    const base = structuredClone(metadata)
    const policy = this.#effectivePolicy(base.policy, request, channel)
    return validateAttachmentMetadata({
      ...base,
      session: { host_id: this.hostId, session_id: sessionId },
      attachment_ref: attachmentRef,
      media_type: attachmentMediaType(base.media_type),
      ...(base.name ? { name: safeSuggestion(base.name) } : {}),
      policy,
    })
  }

  async #lookupCached({ occurrence, deviceId, sessionId, attachmentRef, request, channel, signal }) {
    const key = this.#occurrences.get(occurrence)
    if (key === undefined) return null
    const entry = this.#objects.get(key)
    if (!entry) { this.#occurrences.delete(occurrence); return null }
    if (!this.#cacheUsable(entry)) {
      this.#dropEntry(key)
      this.#log('debug', 'attachment_cache_expired', { stage: 'cache' })
      return null
    }
    // Without the real Access verify route there is no proof the object is
    // alive, so a cache entry is not served. Production always has it.
    // Without the real Access verify route there is no proof the object is
    // alive, so a cache entry is not served. Production always has it.
    if (typeof this.relay?.verify !== 'function') return null
    const outcome = await this.#verifyObject(entry.objectId, deviceId, signal)
    if (outcome !== VERIFY_FOUND) {
      const objectId = entry.objectId
      this.#dropEntry(key)
      await this.#deleteObject(objectId)
      this.#log('info', 'attachment_cache_dead', {
        stage: 'cache', request: sessionId, device: deviceId,
        ...(outcome === VERIFY_MISMATCH ? { code: 'conflict' } : {}),
      })
      return null
    }
    // Refresh LRU order.
    this.#objects.delete(key)
    this.#objects.set(key, entry)
    this.#log('info', 'attachment_cache_hit', {
      stage: 'cache', request: sessionId, device: deviceId,
    })
    return this.#shapeHit(entry.metadata, { request, channel, sessionId, attachmentRef })
  }

  /** Fence one Access scope; resolves true only when the relay accepted it. */
  #fenceScope(scope) {
    if (!this.relay || typeof this.relay.fenceScope !== 'function') return null
    if (typeof scope !== 'string' || scope === '') return null
    const run = Promise.resolve()
      .then(() => this.relay.fenceScope(scope))
      .then(() => { this.#log('info', 'attachment_scope_fenced', { stage: 'fence' }); return true })
      .catch((error) => {
        this.#log('warn', 'attachment_fence_failed', { stage: 'fence', code: wireCode(error) })
        return false
      })
    this.#fences.add(run)
    run.finally(() => { this.#fences.delete(run) })
    return run
  }

  /** Wait for every outstanding best-effort fence (tests and shutdown). */
  async flushFences() {
    while (this.#fences.size > 0) await Promise.all([...this.#fences])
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

  /**
   * Prove the Source still considers this session visible to the device.
   *
   * This is the N2 visibility check. It runs before a cache hit is even
   * considered so a deleted or stale session can never be served from the
   * object cache, and it re-runs inside a flight before that flight reuses a
   * concurrently populated entry.
   */
  async #authorizeSession({ deviceId, channelId, sessionId, signal }) {
    if (typeof this.adapter.getSession !== 'function') return
    const target = await this.adapter.getSession(sessionId, { signal })
    if (signal?.aborted) throw new AdapterError(abortCode(signal))
    if (!target || target.sessionId !== sessionId) throw new AdapterError('not_found')
    this.#authorize({ deviceId, channelId })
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
    return {
      read: (maxBytes, options) => reader.read(maxBytes, options),
      close: (options) => reader.close?.(options),
    }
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
    const reader = transfer.reader
    transfer.reader = null
    if (!reader) return
    try { await reader.close({ cancel }) } catch { /* contained */ }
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

  #touch(transfer) {
    const now = this.now()
    transfer.idleAt = now + transfer.policy.idle_timeout_ms
    this.#armIdle(transfer)
    if (now >= transfer.deadline) throw new AdapterError('expired')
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
   * Resolve an authorized occurrence, stream it into one encrypted spool file
   * and publish exactly one relay object.
   *
   * Native bytes are read incrementally, encrypted frame by frame and written
   * to a temporary file. The file is streamed to Access and unlinked on every
   * path. The handle is admitted before the first native read, so the per
   * device/channel budget, idle window, overall deadline and revocation
   * semantics still fence the upload.
   */
  async open({ request = {}, deviceId, channelId, sessionId, attachmentRef, signal } = {}) {
    const device = deviceId ?? request.device_id
    const channel = channelId ?? request.channel_id
    const trace = request.trace_id
    let settled = false
    const controller = new AbortController()
    const onAbort = () => controller.abort(signal?.reason)
    if (signal) {
      if (signal.aborted) controller.abort(signal.reason)
      else signal.addEventListener?.('abort', onAbort, { once: true })
    }
    try {
      this.#authorize({ deviceId: device, channelId: channel, hostId: request.host_id })
      if (!validId('session_id', sessionId)) throw new AdapterError('invalid_argument')
      if (!validId('attachment_ref', attachmentRef)) throw new AdapterError('invalid_argument')
      if (!this.adapter || typeof this.adapter.openAttachment !== 'function') {
        throw new AdapterError('unsupported_capability')
      }
      if (controller.signal.aborted) throw new AdapterError(abortCode(controller.signal))
      // Session visibility is checked before the cache: a deleted session must
      // never be served from a previously warmed object.
      await this.#authorizeSession({
        deviceId: device, channelId: channel, sessionId, signal: controller.signal,
      })
      if (controller.signal.aborted) throw new AdapterError(abortCode(controller.signal))
      const occurrence = this.#occurrenceKey({ deviceId: device, sessionId, attachmentRef })
      // A pre-flight hit never opens, spools or uploads the native attachment.
      const hit = await this.#lookupCached({
        occurrence, deviceId: device, sessionId, attachmentRef, request, channel,
        signal: controller.signal,
      })
      if (hit) { settled = true; return hit }
      let flight = this.#flights.get(occurrence)
      if (!flight) {
        const started = this.#materialize({
          request, device, channel, sessionId, attachmentRef, trace, controller, occurrence,
        })
        flight = started.finally(() => {
          if (this.#flights.get(occurrence) === flight) this.#flights.delete(occurrence)
        })
        this.#flights.set(occurrence, flight)
      }
      const metadata = await flight
      settled = true
      // Each waiter restamps the shared result for its own request policy.
      return this.#shapeHit(metadata, { request, channel, sessionId, attachmentRef })
    } catch (error) {
      const code = abortCode(controller.signal, wireCode(error))
      this.#log('warn', 'attachment_open_rejected', {
        stage: 'open', code, request: request.request_id, trace, device, channel,
      })
      if (controller.signal.aborted) throw new AdapterError(code)
      throw error instanceof AdapterError ? error : new AdapterError(code, error instanceof Error ? error.message : '')
    } finally {
      signal?.removeEventListener?.('abort', onAbort)
    }
  }

  /**
   * One materialization for one occurrence. The caller already authorized the
   * device/channel and registered (or joined) the single-flight promise.
   */
  async #materialize({ request, device, channel, sessionId, attachmentRef, trace, controller, occurrence }) {
    let opened = null
    let reader = null
    let transfer = null
    let spool = null
    let spooled = null
    let settled = false
    try {
      if (controller.signal.aborted) throw new AdapterError(abortCode(controller.signal))
      // Re-run the N2 visibility check inside the flight: a winner may have
      // populated the cache between the pre-flight lookup and this flight.
      await this.#authorizeSession({
        deviceId: device, channelId: channel, sessionId, signal: controller.signal,
      })
      const hit = await this.#lookupCached({
        occurrence, deviceId: device, sessionId, attachmentRef, request, channel,
        signal: controller.signal,
      })
      if (hit) { settled = true; return hit }
      opened = await this.adapter.openAttachment(sessionId, attachmentRef, { signal: controller.signal })
      if (controller.signal.aborted) throw new AdapterError(abortCode(controller.signal))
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
      if (typeof this.relay?.uploadFile !== 'function') {
        throw new AdapterError('unavailable', 'attachment object transport is not configured')
      }
      this.#admit({ deviceId: device, channelId: channel, size: attachment.size, policy })
      const now = this.now()
      const mediaType = attachmentMediaType(attachment.media_type)
      const name = safeSuggestion(attachment.name)
      transfer = {
        transferId: randomBytes(16).toString('hex'),
        hostId: this.hostId,
        deviceId: device,
        channelId: channel,
        sessionId,
        attachmentRef,
        requestId: request.request_id ?? '',
        traceId: trace,
        mediaType,
        name,
        size: attachment.size,
        policy,
        reader,
        disposed: false,
        resourcesReleased: false,
        controller,
        idleAt: now + policy.idle_timeout_ms,
        deadline: now + policy.overall_timeout_ms,
        idleTimer: null,
        deadlineTimer: null,
      }
      this.#register(transfer)
      this.#armIdle(transfer)
      this.#armDeadline(transfer)

      // The declared size is authoritative and seals the AAD before any byte
      // is read. A zero-byte attachment still gets one final empty frame.
      const key = randomBytes(32)
      const nonce = randomBytes(7)
      const aad = attachmentAad(nonce, attachment.size)
      spool = await AttachmentSpool.create({ key, nonce, aad, dir: this.spoolDir })
      let offset = 0
      for (;;) {
        if (controller.signal.aborted) throw new AdapterError(abortCode(controller.signal))
        if (this.now() >= transfer.deadline) throw new AdapterError('expired')
        const result = await reader.read(policy.max_chunk_bytes, {
          signal: controller.signal, offset,
        })
        if (controller.signal.aborted) throw new AdapterError(abortCode(controller.signal))
        const chunk = result?.bytes ?? result?.data
        if (!(chunk instanceof Uint8Array)) throw new AdapterError('invalid_argument', 'attachment chunk invalid')
        if (chunk.length > 0) {
          offset += chunk.length
          if (offset > attachment.size) throw new AdapterError('payload_digest_mismatch', 'attachment exceeds the declared size')
          if (policy.max_total_bytes > 0 && offset > policy.max_total_bytes) throw new AdapterError('payload_too_large')
          await spool.push(chunk)
          this.#touch(transfer)
        }
        if (result?.eof === true || result?.final === true) break
        if (chunk.length === 0) throw new AdapterError('internal', 'attachment made no progress')
      }
      spooled = await spool.finish()
      spool = null
      if (spooled.plaintextBytes !== attachment.size) {
        throw new AdapterError('payload_digest_mismatch', 'attachment length does not match the declared size')
      }
      // All native bytes are sealed. The upload is bounded by the overall
      // deadline only: a slow uplink must not trip the native-read idle window
      // after the Host has already consumed the source.
      if (transfer.idleTimer) { clearTimeout(transfer.idleTimer); transfer.idleTimer = null }
      transfer.idleAt = transfer.deadline
      const expiresAt = this.now() + this.ttlMs
      const remaining = transfer.deadline - this.now()
      if (remaining <= 0) throw new AdapterError('expired')
      // The scope is recorded before the upload leaves so a revoke that races
      // a commit still fences the conversation.
      this.#rememberScope(device, sessionId)
      const object = await this.relay.uploadFile({
        path: spooled.path,
        bytes: spooled.ciphertextBytes,
        sha256: spooled.ciphertextSha256,
        deviceId: device,
        sessionId,
        channelId: channel,
        purpose: 'PAYLOAD_PURPOSE_ATTACHMENT_PART',
        partId: hex(sha256Bytes(Buffer.from(attachmentRef, 'utf8'))),
        expiresAt,
        signal: controller.signal,
        timeoutMs: remaining,
      })
      await this.#retire(transfer, { reason: 'complete', cancel: false })
      transfer = null
      const metadata = validateAttachmentMetadata({
        session: { host_id: this.hostId, session_id: sessionId },
        attachment_ref: attachmentRef,
        media_type: mediaType,
        ...(name ? { name } : {}),
        size: attachment.size,
        policy,
        expires_at_unix_ms: expiresAt,
        object: {
          object,
          key,
          nonce,
          plaintext_sha256: spooled.plaintextSha256,
          plaintext_bytes: spooled.plaintextBytes,
        },
      })
      this.#storeObject({ occurrence, metadata, deviceId: device, sessionId, attachmentRef })
      settled = true
      this.#log('info', 'attachment_open', {
        stage: 'upload', request: metadata.session.session_id, trace,
        device, channel, bytes: spooled.plaintextBytes,
      })
      return metadata
    } finally {
      await spool?.dispose()
      await spooled?.dispose()
      if (transfer) await this.#retire(transfer, { reason: 'failed', cancel: true })
      else if (!settled) {
        if (reader) await reader.close({ cancel: true })
        else if (typeof opened?.reader?.close === 'function') {
          try { await opened.reader.close({ cancel: true }) } catch { /* contained */ }
        }
      }
      // A transient verify/transport failure fails closed but must not throw
      // away a valid entry: only a definitive 404/409 evicts it.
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

  /**
   * A revoked Device loses every transfer and cached object immediately. A
   * conversation scope is fenced only when this device was its sole uploader:
   * a shared conversation keeps the other device's cache, and the explicit
   * session-gone path owns that fence.
   *
   * Returns the number of active transfers retired, like before. Fencing is
   * best effort and asynchronous; `flushFences()` awaits it.
   */
  revokeDevice(deviceId) {
    let count = 0
    for (const transfer of [...this.#transfers.values()]) {
      if (transfer.deviceId !== deviceId) continue
      this.#retire(transfer, { reason: 'revoked', code: 'forbidden' })
      count++
    }
    const scopes = this.#scopesForDevice(deviceId)
    // Drop the live index first so this device is never counted as "another"
    // device when the shared-scope decision is made.
    this.#deviceScopes.delete(deviceId)
    const evicted = this.#evictWhere(entry => entry.deviceId === deviceId)
    let fenced = 0
    for (const scope of scopes) {
      if (this.#scopeHasOtherDevice(scope, deviceId)) {
        // Another device can still serve from this conversation. Evict only
        // the revoked device's rows and let the session-gone path fence it.
        this.#forgetScope(deviceId, scope)
        continue
      }
      const fence = this.#fenceScope(scope)
      if (!fence) {
        // No relay fence capability: keep the durable hint for a later revoke
        // instead of silently discarding evidence this process cannot use.
        continue
      }
      fenced++
      fence.then((ok) => { if (ok) this.#forgetScope(deviceId, scope) })
    }
    if (count > 0 || evicted > 0 || scopes.size > 0) {
      this.#log('info', 'attachment_device_revoked', {
        stage: 'cleanup', device: deviceId, count, cached: evicted, scopes: scopes.size, fenced,
      })
    }
    return count
  }

  /**
   * End one conversation: evict its cached objects and fence its Access scope.
   *
   * The Host calls this where a watch proves the session is gone
   * (`session_deleted`/`not_found`) so a later open cannot reuse an object
   * reserved before the deletion.
   */
  async revokeScope(sessionId) {
    if (!validId('session_id', sessionId)) return 0
    // Collect the objects before eviction so the Access copies are released
    // rather than only forgotten. A fence alone would leave the ciphertext
    // readable until its TTL if the fence endpoint is unavailable.
    const entries = [...this.#objects.values()].filter((entry) => entry.sessionId === sessionId)
    const evicted = this.#evictWhere((entry) => entry.sessionId === sessionId)
    await Promise.all(entries.map((entry) => this.#deleteObject(entry.objectId)))
    const fence = this.#fenceScope(sessionId)
    // Keep the durable scope rows unless the fence really succeeded. A failed
    // fence then survives for a later revoke instead of leaving the ciphertext
    // readable with no evidence that it still needs fencing.
    const fenced = fence ? await fence : false
    if (fenced) this.#forgetScopeEverywhere(sessionId)
    this.#log('info', 'attachment_scope_revoked', {
      stage: 'cleanup', request: sessionId, cached: evicted, fenced,
    })
    return evicted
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
