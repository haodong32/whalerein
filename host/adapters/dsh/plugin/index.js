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

import { randomBytes } from 'node:crypto'
import { readFileSync, readdirSync, realpathSync } from 'node:fs'
import { createRequire } from 'node:module'
import { dirname, join, resolve } from 'node:path'

import { BUILD_ID } from './src/build.js'
import { createArbiter } from './src/arbiter.js'
import { createAttachmentHandles } from './src/attachments.js'
import { createChannelServer } from './src/channel.js'
import { BRIDGE_PROTOCOL, BRIDGE_VERSION, assertDshSupport, detectFeatures } from './src/constants.js'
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
export const inject = ['connection', 'webServer', 'sessionController']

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

  let healthCheck = null
  let healthCheckAt = 0

  function probeReadiness() {
    if (healthCheck && Date.now() - healthCheckAt < 2_000) return healthCheck
    healthCheckAt = Date.now()
    healthCheck = (async () => {
      const controller = ctx.get?.('sessionController')
      if (!ctx.webServer?.getOrigin() || typeof controller?.list !== 'function') return false
      const result = await controller.list({}, AbortSignal.timeout(300))
      return Array.isArray(result?.items)
    })()
    return healthCheck
  }

  async function start() {
    // Refuse an unsupported DSH before any registration or announcement state
    // is touched, so a profile is never half-enrolled on an incompatible host.
    const dshVersion = typeof config.dsh_version === 'string' && config.dsh_version !== ''
      ? config.dsh_version
      : detectDshVersion()
    assertDshSupport({ version: dshVersion, ctx })
    if (closed) return
    const profile = await detectProfile({ home })
    // Disposal may win any await. Every boundary below rechecks it and a late
    // start never publishes state that a completed shutdown already skipped.
    if (closed) return
    const liveSlots = liveSlotNumbers(home, profile)
    const registration = await loadRegistration({
      home,
      profile,
      liveSlots,
      instanceId,
    })
    if (closed) {
      // The durable registration record is the next start's identity; only the
      // live incarnation material is abandoned.
      state = null
      registrationPath = null
      return
    }
    state = registration.state
    registrationPath = registration.path
    paths = announcementPaths(home, profile, instanceId)
    const secret = randomBytes(32).toString('hex')
    // DSH composes plugins before every service is available. Waiting for the
    // session controller avoids announcing a permanently partial bridge when
    // the Hub attaches immediately after a profile restart.
    let features = Array.isArray(config.features) ? config.features : detectFeatures(ctx)
    if (!Array.isArray(config.features)) {
      for (let attempt = 0; attempt < 100 && !features.includes('session_list'); attempt += 1) {
        await new Promise((resolve) => setTimeout(resolve, 100))
        if (closed) return
        features = detectFeatures(ctx)
      }
    }
    if (closed) return
    const attachment = createAttachmentHandles(() => (
      typeof ctx.get === 'function' ? ctx.get('attachments') : null
    ))

    const opened = await createChannelServer({
      registrationId: state.registration_id,
      instanceId,
      profile,
      secret,
      features,
      dshVersion,
      bridgeVersion: BRIDGE_VERSION,
      buildId: BUILD_ID,
      isReady: probeReadiness,
      arbiter,
      getWebPeer,
      enrolledHub: state.hub_id,
      onEnroll: async (hubId) => {
        state = await trustHub(registrationPath, state, hubId)
      },
      onRevoke: async () => {
        state = await revokeRegistration(registrationPath, state)
      },
      openAttachment: attachment.openAttachment,
      pullAttachment: attachment.pullAttachment,
      closeAttachment: attachment.closeAttachment,
    })
    if (closed) {
      // The dispose ran while the listener was binding; it had no channel to
      // close, so this start hands the partial one to the shared teardown.
      channel = opened
      await teardown()
      return
    }
    channel = opened
    await publishAnnouncement(
      paths,
      {
        protocol: BRIDGE_PROTOCOL,
        bridge_version: BRIDGE_VERSION,
        build_id: BUILD_ID,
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
    if (closed) {
      // A dispose that raced the publication cannot have removed files that
      // were written after it ran, so remove the announcement and secret now.
      await teardown()
      return
    }
    ready = true
  }

  const started = start().catch((error) => {
    // Only stable codes and messages from this plugin are logged; the launch
    // token and channel secret never enter a log line.
    logError(error instanceof Error ? error.message : 'bridge start failed')
  })

  // Remove every live artifact this process may have published. Idempotent:
  // a racing dispose and a late start may both call it.
  async function teardown() {
    const openChannel = channel
    channel = null
    if (openChannel) await openChannel.close().catch(() => {})
    const livePaths = paths
    if (livePaths) await removeAnnouncement(livePaths)
  }

  async function shutdown() {
    if (closed) {
      // A dispose that raced startup may have run before the channel or the
      // announcement existed. Clean whatever the start published afterwards.
      await teardown()
      return
    }
    closed = true
    try {
      if (typeof disposeApproval === 'function') disposeApproval()
    } catch {
      // listener disposal is contained
    }
    arbiter.close()
    await teardown()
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
    // Inspectable live channel. A disposed bridge holds none; tests and
    // diagnostics use this to prove it and to release a leaked listener.
    channel: () => channel,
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