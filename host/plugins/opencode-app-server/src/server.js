/**
 * Composition root and in-process singleton host for OpenCode v2.
 *
 * OpenCode Desktop's background service invokes `setup(ctx)` once per opened
 * workspace directory in the same process. `attachWorkspace` shares one
 * App Server instance (one Unix socket, `profile: "Local"`) across all active
 * workspaces in the process, routing RPC calls via `createWorkspaceRouter` and
 * deduplicating cross-workspace events by `event.id`.
 */

import { realpath, stat } from 'node:fs/promises'
import { fileURLToPath } from 'node:url'

import {
  cleanupDeadEndpoints,
  createApprovalArbiter,
  createAttachments,
  createRequestDedupe,
  createWorkspaceImageRegistry,
  runtimeDirectory,
  startTransport,
} from '@whalerein/app-server-kit'

import { createApprovals } from './approvals.js'
import { FEATURES, IMPLEMENTED_METHODS, PROMPT_CAPABILITIES } from './constants.js'
import { createIdentity } from './identity.js'
import { createLive } from './live.js'
import { createModels } from './models.js'
import { OPENCODE_PRODUCT } from './product.js'
import { createQuestions } from './questions.js'
import { createWorkspaceRouter } from './router.js'
import { createSessions } from './sessions.js'

const WINDOWS_MESSAGE = 'The OpenCode app server does not support Windows'
const MAX_SEEN_EVENTS = 1024
const DEFAULT_PUMP_RETRY_DELAY_MS = 100
const DEFAULT_PUMP_MAX_RETRY_DELAY_MS = 5000
const MAX_PUMP_RETRY_DELAY_MS = 60_000
const MAX_PUMP_RETRY_CAP_MS = 300_000

function boundedDelay(value, fallback, max) {
  return Number.isFinite(value) && value >= 0 ? Math.min(Math.floor(value), max) : fallback
}

async function canonicalDirectory(raw) {
  const dir = typeof raw === 'string' && raw.length > 0 ? raw : process.cwd()
  try {
    return await realpath(dir)
  } catch {
    return dir
  }
}

/**
 * Build one isolated app server instance (used directly by tests and by the
 * in-process singleton host).
 */
export async function createAppServer({ ctx, options = {} } = {}) {
  if (process.platform === 'win32') throw new Error(WINDOWS_MESSAGE)
  if (!ctx || typeof ctx !== 'object') throw new TypeError('OpenCode app server requires the OpenCode v2 plugin context')
  const version = options.productVersion ?? ctx.app?.version
  const identity = await createIdentity({
    version,
    configDir: options.configDir,
    env: options.env,
    home: options.home,
  })
  const router = createWorkspaceRouter()
  const arbiter = createApprovalArbiter({ ttlMs: options.approvalTtlMs })
  const live = createLive()
  const models = createModels({ client: router.client })
  const approvals = createApprovals({ client: router.client, arbiter })
  let sessions
  const questions = createQuestions({
    client: router.client,
    onChanged: sessionId => sessions?.notifyQuestionsChanged(sessionId),
  })
  const workspaceImages = createWorkspaceImageRegistry()
  const attachments = createAttachments(null, { workspaceImages })
  sessions = createSessions({
    client: router.client,
    live,
    approvals,
    models,
    questions,
    workspaceImages,
  })
  const methods = {
    ...sessions.methods,
    ...models.methods,
    ...approvals.methods,
    ...questions.methods,
    ...attachments,
  }
  const dedupe = createRequestDedupe({
    ttlMs: options.dedupeTtlMs,
    maxEntries: options.dedupeMaxEntries,
    cacheable: result => result?.outcome === 'accepted',
  })

  let transport
  let closed = false
  let closing
  const workspacePumps = new Map()
  const seenEvents = new Set()
  const pumpRetryDelayMs = boundedDelay(options.pumpRetryDelayMs, DEFAULT_PUMP_RETRY_DELAY_MS, MAX_PUMP_RETRY_DELAY_MS)
  const pumpMaxRetryDelayMs = Math.max(
    pumpRetryDelayMs,
    boundedDelay(options.pumpMaxRetryDelayMs, DEFAULT_PUMP_MAX_RETRY_DELAY_MS, MAX_PUMP_RETRY_CAP_MS),
  )

  function rememberEventId(id) {
    if (typeof id !== 'string' || id.length === 0) return true
    if (seenEvents.has(id)) return false
    seenEvents.add(id)
    if (seenEvents.size > MAX_SEEN_EVENTS) {
      seenEvents.delete(seenEvents.values().next().value)
    }
    return true
  }

  async function handleEvent(nativeEvent, workspaceDir) {
    if (closed) return
    const eventDir = nativeEvent?.location?.directory
    if (workspaceDir && typeof eventDir === 'string' && eventDir.length > 0 && eventDir !== workspaceDir) {
      return
    }
    if (!rememberEventId(nativeEvent?.id)) return
    const sid = nativeEvent?.data?.sessionID ?? nativeEvent?.data?.id
    if (workspaceDir && typeof sid === 'string' && sid.length > 0 && nativeEvent?.type?.startsWith('session.')) {
      router.rememberSession(sid, workspaceDir)
    }
    try {
      await sessions.handleEvent(nativeEvent, workspaceDir)
    } catch {
      // Event projections must never crash the host process.
    }
  }

  function startPumpFor(workspaceDir, workspaceCtx) {
    if (options.subscribeEvents === false || typeof workspaceCtx.event?.subscribe !== 'function') {
      return () => {}
    }
    let stopped = false
    let iterator = null
    let cancelBackoff = null

    function release(current) {
      if (current && typeof current.return === 'function') {
        void Promise.resolve().then(() => current.return()).catch(() => {})
      }
    }

    function backoff(delayMs) {
      return new Promise(resolve => {
        let settled = false
        let timer
        const finish = () => {
          if (settled) return
          settled = true
          cancelBackoff = null
          resolve()
        }
        timer = setTimeout(finish, delayMs)
        timer.unref?.()
        cancelBackoff = () => {
          clearTimeout(timer)
          finish()
        }
      })
    }

    // Supervised pump: resubscribe after any unexpected subscribe failure,
    // iterator error, or early stream end while this workspace is still
    // attached. Backoff is bounded and cancellable by stop/close; deliberate
    // teardown never resubscribes. Replayed events are deduplicated by
    // `rememberEventId`, and after each re-establishment open watches receive
    // `session.gap` (plus bridge re-hydration) so missed frames between the
    // old and new stream are reconciled instead of silently lost.
    void (async () => {
      let failures = 0
      let interruptionReason = 'native_watch_unavailable'
      while (!stopped && !closed) {
        try {
          const stream = await workspaceCtx.event.subscribe()
          if (stopped || closed) {
            if (stream && typeof stream[Symbol.asyncIterator] === 'function') {
              release(stream[Symbol.asyncIterator]())
            }
            return
          }
          if (!stream || typeof stream[Symbol.asyncIterator] !== 'function') {
            throw new Error('OpenCode event.subscribe did not return an async iterable')
          }
          iterator = stream[Symbol.asyncIterator]()
          if (failures > 0) {
            // The native stream was re-established after an outage.
            void sessions.reconcileAfterEventStreamGap(interruptionReason).catch(() => {})
          }
          while (!stopped && !closed) {
            const step = await iterator.next()
            if (stopped || closed) break
            if (step.done) {
              interruptionReason = 'native_watch_closed'
              break
            }
            failures = 0
            await handleEvent(step.value, workspaceDir)
          }
        } catch {
          interruptionReason = 'native_watch_unavailable'
        }
        const current = iterator
        iterator = null
        release(current)
        if (stopped || closed) return
        failures += 1
        const delayMs = Math.min(pumpMaxRetryDelayMs, pumpRetryDelayMs * 2 ** Math.min(failures - 1, 16))
        await backoff(Math.max(0, delayMs))
      }
    })()

    return () => {
      stopped = true
      cancelBackoff?.()
      const current = iterator
      iterator = null
      release(current)
    }
  }

  async function addWorkspace(workspaceCtx) {
    if (closed) return false
    const dir = await canonicalDirectory(workspaceCtx.location?.directory)
    if (closed) return false
    const previousStop = workspacePumps.get(dir)
    if (previousStop) previousStop()
    const unregister = router.register(dir, workspaceCtx)
    const stopPump = startPumpFor(dir, workspaceCtx)
    workspacePumps.set(dir, stopPump)
    return () => {
      if (workspacePumps.get(dir) === stopPump) workspacePumps.delete(dir)
      stopPump()
      unregister()
    }
  }

  const advertisedCapabilities = Object.freeze([...IMPLEMENTED_METHODS, ...PROMPT_CAPABILITIES])
  const runDirectory = options.directory ?? runtimeDirectory({ product: OPENCODE_PRODUCT })
  if (options.transport !== false) {
    await cleanupDeadEndpoints({ directory: runDirectory })
    transport = await startTransport({
      product: OPENCODE_PRODUCT,
      identity,
      methods,
      capabilities: [...advertisedCapabilities],
      features: FEATURES,
      directory: runDirectory,
      dedupe,
      limits: options.limits,
      listen: options.listen,
    })
  }

  const initialDetach = await addWorkspace(ctx)

  async function close() {
    closing ??= (async () => {
      closed = true
      for (const stopPump of workspacePumps.values()) stopPump()
      workspacePumps.clear()
      seenEvents.clear()
      sessions.close()
      approvals.close()
      questions.clear()
      live.clear()
      models.clear()
      await transport?.close()
      dedupe.close()
    })()
    return closing
  }

  return {
    identity,
    methods,
    capabilities: advertisedCapabilities,
    features: FEATURES,
    router,
    addWorkspace,
    initialDetach,
    handleEvent,
    close,
    endpoint: transport?.endpoint,
    directory: runDirectory,
  }
}

const SINGLETON_KEY = Symbol.for('whalerein.opencode.appServerHost')

function singletonSlot() {
  if (!globalThis[SINGLETON_KEY]) {
    globalThis[SINGLETON_KEY] = { host: null, generation: null, queue: null }
  }
  return globalThis[SINGLETON_KEY]
}

function enqueueSlot(slot, task) {
  const previous = slot.queue ?? Promise.resolve()
  const next = previous.catch(() => {}).then(task)
  slot.queue = next
  const release = () => {
    if (slot.queue === next) slot.queue = null
  }
  void next.then(release, release)
  return next
}

async function moduleGeneration() {
  try {
    const info = await stat(fileURLToPath(import.meta.url))
    return `${Math.trunc(info.mtimeMs)}:${info.size}`
  } catch {
    return OPENCODE_PRODUCT.serverVersion
  }
}

function makeDetach(slot, server, detachFn) {
  return () => enqueueSlot(slot, async () => {
    detachFn()
    if (server.router.size() === 0 && slot.host === server) {
      slot.host = null
      slot.generation = null
      await server.close()
    }
  })
}

/**
 * Attach one OpenCode v2 workspace context to the process-wide singleton App
 * Server. Uses a `globalThis` symbol slot keyed by the plugin file's
 * `(mtime, size)` generation so cache-busted ESM imports for multiple
 * workspaces share one Unix socket, while a hot-reloaded updated plugin file
 * cleanly replaces the previous server.
 */
export async function attachWorkspace({ ctx, options = {} } = {}) {
  const slot = singletonSlot()
  return enqueueSlot(slot, async () => {
    const generation = await moduleGeneration()
    for (;;) {
      if (!slot.host || slot.generation !== generation) {
        const stale = slot.host
        slot.host = null
        slot.generation = null
        if (stale) await stale.close().catch(() => {})
        const server = await createAppServer({ ctx, options })
        slot.host = server
        slot.generation = generation
        return makeDetach(slot, server, server.initialDetach)
      }
      const server = slot.host
      const detach = await server.addWorkspace(ctx)
      if (!detach) {
        if (slot.host === server) {
          slot.host = null
          slot.generation = null
        }
        continue
      }
      return makeDetach(slot, server, detach)
    }
  })
}
