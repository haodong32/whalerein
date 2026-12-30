/**
 * Composition root for one OpenCode directory instance.
 *
 * `src/index.js` is the OpenCode plugin entry (exactly one default export);
 * this module wires the product spec, identity, kit transport, approval
 * arbiter, model/session bridges and the runtime event hook into one server so
 * unit tests can drive the RPC methods and event pump without opening a socket
 * (`transport:false`) or with an injected transport.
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
 * Build one app server instance for an OpenCode directory instance.
 *
 * @param {object} options
 * @param {object} options.input OpenCode `PluginInput`
 * @param {object} [options.options] plugin options (all optional)
 * @param {boolean} [options.options.transport=true] start the kit transport
 * @param {string} [options.options.productVersion] injected native version
 * @param {string} [options.options.directory] runtime-directory override
 * @param {() => number} [options.options.clock] clock, injectable for tests
 * @returns {Promise<object>} `{identity, methods, capabilities, features, hooks,
 *   close, endpoint, directory}`
 */
export async function createAppServer({ input, options = {} } = {}) {
  if (process.platform === 'win32') throw new Error(WINDOWS_MESSAGE)
  if (!input || typeof input !== 'object') throw new TypeError('OpenCode app server requires the OpenCode plugin input')
  const directory = typeof input.directory === 'string' && input.directory.length > 0
    ? input.directory
    : process.cwd()
  const rawClient = input.client
  const client = createClient(rawClient, directory)
  const identity = await createIdentity({
    directory,
    serverUrl: input.serverUrl,
    version: options.productVersion,
    fetchImpl: options.fetchImpl,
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
  // Only a definite admission is replayable; an uncertain native outcome must
  // be retried rather than reported as the original request's result.
  const dedupe = createRequestDedupe({
    ttlMs: options.dedupeTtlMs,
    maxEntries: options.dedupeMaxEntries,
    cacheable: result => result?.outcome === 'accepted',
  })

  let transport
  let closed = false
  let closing
  const runDirectory = options.directory ?? runtimeDirectory({ product: OPENCODE_PRODUCT })
  if (options.transport !== false) {
    // A crashed predecessor can leave a dead socket behind; cleanup only
    // removes entries that fail the connect probe (and never symlinks).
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

  async function close() {
    closing ??= (async () => {
      closed = true
      sessions.close()
      approvals.close()
      live.clear()
      models.clear()
      await transport?.close()
      dedupe.close()
    })()
    return closing
  }

  async function event({ event: nativeEvent } = {}) {
    if (closed) return
    try {
      await sessions.handleEvent({ event: nativeEvent })
    } catch {
      // Hooks must never throw into OpenCode: a failed projection is recovered
      // by the client re-reading history after a gap/reset.
    }
  }

  // OpenCode calls the `config` hook once per instance with the full resolved
  // config; its `model` is the project/global default selection.
  function configHook(config) {
    try {
      models.setConfig(config)
    } catch {
      // A malformed config must not break plugin registration.
    }
    return undefined
  }

  async function dispose() {
    await close()
  }

  return {
    identity,
    methods,
    capabilities: IMPLEMENTED_METHODS,
    features: FEATURES,
    hooks: { event, config: configHook, dispose },
    close,
    endpoint: transport?.endpoint,
    directory: runDirectory,
  }
}
