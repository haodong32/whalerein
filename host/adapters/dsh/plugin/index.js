// WhaleRein Hub thin bridge for one DSH Web profile.
//
// Responsibilities, and nothing else:
//  1. register this runtime on a same-user authenticated loopback channel;
//  2. pin the first Hub identity and reject a foreign one;
//  3. hand over a fresh authenticated Web peer after DSH is ready;
//  4. arbitrate tool approvals with DSH's own answerer and return scoped
//     receipts;
//  5. persist only registration/enrollment state.
//
// Ordinary conversation never crosses this plugin: the Rust adapter uses DSH's
// Web API directly. No launch token, cookie or agent content is logged.

import { createHash, randomBytes } from 'node:crypto'
import { readFileSync, readdirSync, realpathSync } from 'node:fs'
import { createRequire } from 'node:module'
import { dirname, join, resolve } from 'node:path'

import { createArbiter } from './src/arbiter.js'
import { createChannelServer } from './src/channel.js'
import { BRIDGE_PROTOCOL, BRIDGE_VERSION, detectFeatures } from './src/constants.js'
import {
  announcementPaths,
  detectProfile,
  loadRegistration,
  publishAnnouncement,
  removeAnnouncement,
  resolveDshHome,
  revokeRegistration,
  sanitizeProfile,
  trustHub,
} from './src/state.js'

export const name = 'whalerein-hub-dsh-bridge'
export const inject = ['connection', 'webServer']

export function apply(ctx, config = {}) {
  const home = config.dsh_home ? resolve(String(config.dsh_home)) : resolveDshHome()
  const instanceId = typeof config.instance_id === 'string' && config.instance_id !== ''
    ? config.instance_id
    : randomBytes(16).toString('hex')
  const usedAuditIds = new Set()
  // Constructed synchronously so an approval arriving before the local channel
  // is ready is still arbitrated instead of leaking to another answerer.
  const arbiter = createArbiter({
    instanceId,
    ttlMs: Number.isFinite(config.approval_ttl_ms) ? config.approval_ttl_ms : undefined,
    onChange: (type, payload) => {
      const event = approvalEvent(type, payload)
      if (event === null) return
      try {
        channel?.broadcast(event)
      } catch {
        // A subscriber that vanished is not an approval failure.
      }
    },
  })
  let channel = null
  let ready = false
  let closed = false
  let state = null
  let paths = null
  let registrationPath = null

  const disposeApproval = typeof ctx.on === 'function'
    ? ctx.on('approval/request', (request, next) => onApproval(request, next), {
        global: true,
        prepend: true,
      })
    : null

  function bounded(value, limit) {
    const text = typeof value === 'string' ? value : ''
    return text.length > limit ? text.slice(0, limit) : text
  }

  function findAuditId(session, request) {
    if (!session || typeof session.snapshotEvents !== 'function') return null
    let events
    try {
      const seq = typeof session.seq === 'number' ? session.seq : 0
      events = session.snapshotEvents(Math.max(0, seq - 8))
    } catch {
      return null
    }
    for (let index = events.length - 1; index >= 0; index -= 1) {
      const event = events[index]
      if (event?.type !== 'approval/asked') continue
      const data = event.data ?? {}
      if (data.toolName !== request.toolName) continue
      if ((data.callId ?? '') !== (request.callId ?? '')) continue
      if ((data.reason ?? '') !== (request.reason ?? '')) continue
      const id = String(data.id ?? '')
      if (id !== '' && !usedAuditIds.has(id)) {
        usedAuditIds.add(id)
        return id
      }
    }
    return null
  }

  function onApproval(request, next) {
    if (closed || typeof next !== 'function') return next?.()
    const session = request?.agent?.session
    const sessionId = String(session?.id ?? request?.agent?.sessionId ?? request?.agent?.id ?? '')
    if (sessionId === '') return next()
    if (request?.signal?.aborted) return Promise.resolve('cancelled')
    const entry = arbiter.begin({
      sessionId,
      toolName: bounded(request?.toolName, 128),
      callId: bounded(request?.callId, 128),
      reason: bounded(request?.reason, 512),
      auditId: findAuditId(session, request),
    })
    const onAbort = () => arbiter.cancel(entry.notice.native_id)
    request?.signal?.addEventListener?.('abort', onAbort, { once: true })
    return arbiter
      .race(entry, Promise.resolve().then(() => next()))
      .then((result) => result.outcome)
      .finally(() => request?.signal?.removeEventListener?.('abort', onAbort))
  }

  async function getWebPeer() {
    if (typeof ctx.connection?.authenticatedUrl !== 'function') {
      throw new Error('DSH connection is not ready')
    }
    if (typeof ctx.webServer?.getOrigin !== 'function') {
      throw new Error('DSH web server is not ready')
    }
    const origin = ctx.webServer.getOrigin()
    const url = ctx.connection.authenticatedUrl(origin)
    return { url, origin }
  }

  async function start() {
    const profile = await detectProfile({ home })
    const liveSlots = liveSlotNumbers(home, profile)
    const registration = await loadRegistration({
      home,
      profile,
      liveSlots,
      instanceId,
    })
    state = registration.state
    registrationPath = registration.path
    paths = announcementPaths(home, profile, instanceId)
    const secret = randomBytes(32).toString('hex')
    const dshVersion = detectDshVersion()
    const features = Array.isArray(config.features) ? config.features : detectFeatures(ctx)
    const attachmentHandles = new Map()

  function attachmentService() {
    if (typeof ctx.get !== 'function') return null
    const service = ctx.get('attachments')
    return service && typeof service.readImage === 'function' ? service : null
  }

  async function openAttachment(encoded) {
    const service = attachmentService()
    if (!service) throw new Error('attachments unavailable')
    let ref
    try {
      ref = JSON.parse(encoded)
    } catch {
      throw new Error('invalid attachment reference')
    }
    const handle = randomBytes(16).toString('hex')
    const isImage = typeof ref?.mediaType === 'string' && ref.mediaType.startsWith('image/')
    if (isImage) {
      const stored = await service.readImage(ref)
      const data = stored?.data
      if (!(data instanceof Uint8Array)) throw new Error('attachment read failed')
      attachmentHandles.set(handle, { data, offset: 0, total: data.length, hash: createHash('sha256') })
      return {
        handle,
        media_type: ref.mediaType,
        name: typeof ref.name === 'string' ? ref.name : '',
        size: data.length,
      }
    }
    if (typeof service.readFileStream !== 'function') throw new Error('file attachments unavailable')
    const iterator = service.readFileStream(ref)[Symbol.asyncIterator]()
    const total = Number.isSafeInteger(ref?.bytes) && ref.bytes >= 0 ? ref.bytes : 0
    attachmentHandles.set(handle, { iterator, pending: null, offset: 0, total, hash: createHash('sha256') })
    return {
      handle,
      media_type: ref?.mediaType ?? 'application/octet-stream',
      name: typeof ref?.name === 'string' ? ref.name : '',
      size: total,
    }
  }

  async function pullAttachment(handle, offset, length) {
    const entry = attachmentHandles.get(handle)
    if (!entry) throw new Error('attachment handle is not open')
    const limit = Math.max(1, Math.min(8 * 1024 * 1024, Number(length) || 8 * 1024 * 1024))
    let chunk
    if (entry.data) {
      if (offset !== entry.offset) throw new Error('attachment offset mismatch')
      chunk = entry.data.subarray(offset, Math.min(entry.data.length, offset + limit))
      entry.offset += chunk.length
      entry.hash.update(chunk)
      const final = entry.offset >= entry.data.length
      return {
        data: Buffer.from(chunk).toString('base64'),
        offset,
        final,
        total_size: entry.total,
        ...(final ? { sha256: entry.hash.digest('hex') } : {}),
      }
    }
    if (offset !== entry.offset) throw new Error('attachment offset mismatch')
    const parts = []
    let count = 0
    while (count < limit) {
      if (entry.pending === undefined) break
      if (entry.pending === null) {
        const next = await entry.iterator.next()
        entry.pending = next.done ? undefined : next.value
        if (entry.pending === undefined) break
      }
      const value = entry.pending
      entry.pending = null
      const take = value.subarray(0, limit - count)
      parts.push(take)
      count += take.length
      if (take.length < value.length) {
        entry.pending = value.subarray(take.length)
        break
      }
    }
    chunk = Buffer.concat(parts.map(part => Buffer.from(part)))
    entry.offset += chunk.length
    entry.hash.update(chunk)
    const final = entry.pending === undefined
    return {
      data: chunk.toString('base64'),
      offset,
      final,
      total_size: entry.total,
      ...(final ? { sha256: entry.hash.digest('hex') } : {}),
    }
  }

  async function closeAttachment(handle, cancel) {
    const entry = attachmentHandles.get(handle)
    if (!entry) return { closed: false, cancelled: false }
    attachmentHandles.delete(handle)
    if (entry.iterator && typeof entry.iterator.return === 'function') {
      await entry.iterator.return()
    }
    return { closed: true, cancelled: cancel === true }
  }

  channel = await createChannelServer({
      registrationId: state.registration_id,
      instanceId,
      profile,
      secret,
      features,
      dshVersion,
      bridgeVersion: BRIDGE_VERSION,
      arbiter,
      getWebPeer,
      enrolledHub: state.hub_id,
      onEnroll: async (hubId) => {
        state = await trustHub(registrationPath, state, hubId)
      },
      onRevoke: async () => {
        state = await revokeRegistration(registrationPath, state)
      },
      openAttachment,
      pullAttachment,
      closeAttachment,
    })
    await publishAnnouncement(
      paths,
      {
        protocol: BRIDGE_PROTOCOL,
        bridge_version: BRIDGE_VERSION,
        dsh_version: dshVersion,
        profile,
        registration_id: state.registration_id,
        instance_id: instanceId,
        pid: process.pid,
        started_at_unix_ms: Date.now(),
        addr: channel.addr,
        slot: state.slot,
        features,
      },
      secret,
    )
    ready = true
  }

  const started = start().catch((error) => {
    // Only stable codes and messages from this plugin are logged; the launch
    // token and channel secret never enter a log line.
    logError(error instanceof Error ? error.message : 'bridge start failed')
  })

  async function shutdown() {
    if (closed) return
    closed = true
    try {
      if (typeof disposeApproval === 'function') disposeApproval()
    } catch {
      // listener disposal is contained
    }
    arbiter.close()
    if (channel) await channel.close().catch(() => {})
    if (paths) await removeAnnouncement(paths)
  }

  if (ctx && typeof ctx.effect === 'function') {
    ctx.effect(() => shutdown, 'whalerein-hub-dsh-bridge')
  }

  return {
    name,
    home,
    instanceId,
    arbiter,
    get ready() {
      return ready
    },
    get profile() {
      return state?.profile ?? null
    },
    registration: () => state,
    start: () => started,
    shutdown,
    findAuditId,
  }
}

function logError(message) {
  const bounded = typeof message === 'string' ? message.slice(0, 240) : 'bridge error'
  console.error(`whalerein-hub-dsh-bridge: ${bounded}`)
}

function liveSlotNumbers(home, profile) {
  const instances = join(home, 'whalerein-hub', 'instances')
  let entries
  try {
    entries = readdirSync(instances)
  } catch {
    return []
  }
  const prefix = `${sanitizeProfile(profile)}-`
  const slots = []
  for (const entry of entries) {
    if (!entry.startsWith(prefix) || !entry.endsWith('.json') || entry.endsWith('-registration.json')) continue
    try {
      const parsed = JSON.parse(readFileSync(join(instances, entry), 'utf8'))
      if (typeof parsed.pid !== 'number' || parsed.pid === process.pid) continue
      try {
        process.kill(parsed.pid, 0)
      } catch {
        continue
      }
      const slot = Number.isInteger(parsed.slot)
        ? parsed.slot
        : Number.parseInt(String(parsed.registration_id ?? '').split('-').at(-1), 10)
      slots.push(Number.isInteger(slot) && slot > 0 ? slot : 1)
    } catch {
      // A partially written or foreign file is ignored, never deleted.
    }
  }
  return slots
}

function detectDshVersion() {
  try {
    const require = createRequire(import.meta.url)
    const manifest = require('@deepseek-ai/dsh/package.json')
    if (manifest && typeof manifest.version === 'string') return manifest.version
  } catch {
    // The CLI package may not be resolvable from a profile; fall through.
  }
  try {
    const bin = realpathSync(process.argv[1])
    const manifest = JSON.parse(readFileSync(join(dirname(dirname(bin)), 'package.json'), 'utf8'))
    if (typeof manifest.version === 'string') return manifest.version
  } catch {
    // Unknown version is reported honestly rather than guessed.
  }
  return 'unknown'
}

export default { name, inject, apply }

export function approvalEvent(type, payload) {
  if (type === 'approval_requested') return { event: 'approval_requested', request: payload }
  if (type === 'approval_resolved') return { event: 'approval_resolved', native_id: payload.native_id }
  return null
}