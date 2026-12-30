/**
 * Composition root for one OpenCode v2 location instance.
 *
 * `src/index.js` is the OpenCode v2 plugin entry (`{ id, setup }`); this
 * module wires the product spec, identity, kit transport, approval arbiter,
 * model/session bridges and background `ctx.event.subscribe()` pump into one
 * server so unit tests can drive RPC methods and events without opening a
 * socket (`transport:false`) or with a live socket.
 */

import {
  cleanupDeadEndpoints, createApprovalArbiter, createRequestDedupe, runtimeDirectory, startTransport,
} from '@whalerein/app-server-kit'

import { createApprovals } from './approvals.js'
import { createClient } from './client.js'
import { FEATURES, IMPLEMENTED_METHODS } from './constants.js'
import { createIdentity } from './identity.js'
import { createLive } from './live.js'
import { createModels } from './models.js'
import { OPENCODE_PRODUCT } from './product.js'
import { createSessions } from './sessions.js'

const WINDOWS_MESSAGE = 'The OpenCode app server does not support Windows'

/**
 * Build one app server instance for an OpenCode v2 location context.
 *
 * @param {object} options
 * @param {object} options.ctx OpenCode v2 `setup(ctx)` context
 * @param {object} [options.options] plugin options (all optional)
 * @param {boolean} [options.options.transport=true] start the kit transport
 * @param {boolean} [options.options.subscribeEvents=true] consume `ctx.event.subscribe()`
 * @param {string} [options.options.productVersion] injected native version
 * @param {string} [options.options.directory] runtime-directory override
 * @returns {Promise<object>} `{identity, methods, capabilities, features,
 *   handleEvent, close, endpoint, directory}`
 */
export async function createAppServer({ ctx, options = {} } = {}) {
  if (process.platform === 'win32') throw new Error(WINDOWS_MESSAGE)
  if (!ctx || typeof ctx !== 'object') throw new TypeError('OpenCode app server requires the OpenCode v2 plugin context')
  const directory = typeof ctx.location?.directory === 'string' && ctx.location.directory.length > 0
    ? ctx.location.directory
    : process.cwd()
  const version = options.productVersion ?? ctx.app?.version
  const client = createClient(ctx, directory)
  const identity = await createIdentity({
    directory,
    version,
    configDir: options.configDir,
    env: options.env,
    home: options.home,
  })
  const arbiter = createApprovalArbiter({ ttlMs: options.approvalTtlMs })
  const live = createLive()
  const models = createModels({ client })
  const approvals = createApprovals({ client, arbiter })
  const sessions = createSessions({ client, directory: identity.profile_dir, live, approvals, models })
  const methods = { ...sessions.methods, ...models.methods, ...approvals.methods }
  const dedupe = createRequestDedupe({
    ttlMs: options.dedupeTtlMs,
    maxEntries: options.dedupeMaxEntries,
    cacheable: result => result?.outcome === 'accepted',
  })

  let transport
  let closed = false
  let closing
  let eventIterator = null
  const runDirectory = options.directory ?? runtimeDirectory({ product: OPENCODE_PRODUCT })
  if (options.transport !== false) {
    await cleanupDeadEndpoints({ directory: runDirectory })
    transport = await startTransport({
      product: OPENCODE_PRODUCT,
      identity,
      methods,
      capabilities: [...IMPLEMENTED_METHODS],
      features: FEATURES,
      directory: runDirectory,
      dedupe,
      limits: options.limits,
      listen: options.listen,
    })
  }

  async function handleEvent(nativeEvent) {
    if (closed) return
    try {
      await sessions.handleEvent(nativeEvent)
    } catch {
      // Event projections must never crash the host process.
    }
  }

  function startEventPump() {
    if (options.subscribeEvents === false || typeof ctx.event?.subscribe !== 'function') return
    void (async () => {
      try {
        const stream = await client.eventSubscribe()
        if (closed || !stream || typeof stream[Symbol.asyncIterator] !== 'function') return
        eventIterator = stream[Symbol.asyncIterator]()
        while (!closed) {
          const step = await eventIterator.next()
          if (step.done || closed) break
          await handleEvent(step.value)
        }
      } catch {
        // Stream shutdown during host teardown is expected.
      }
    })()
  }

  startEventPump()

  async function close() {
    closing ??= (async () => {
      closed = true
      const iterator = eventIterator
      eventIterator = null
      if (iterator && typeof iterator.return === 'function') {
        void Promise.resolve().then(() => iterator.return()).catch(() => {})
      }
      sessions.close()
      approvals.close()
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
    capabilities: IMPLEMENTED_METHODS,
    features: FEATURES,
    handleEvent,
    close,
    endpoint: transport?.endpoint,
    directory: runDirectory,
  }
}
