/**
 * NDJSON JSON-RPC 2.0 transport shared by every WhaleRein app server.
 *
 * One newline-delimited JSON stream per client, a private runtime endpoint
 * (Unix socket, loopback TCP with an owner token, or the Windows owner-DACL
 * named pipe), per-connection request queueing, watch backpressure with gap
 * collapse, bulk transfer wiring, mandatory incarnation fencing and
 * `client_request_id` dedupe.
 */

import { randomBytes, timingSafeEqual } from 'node:crypto'
import { once } from 'node:events'
import { chmod, unlink, writeFile } from 'node:fs/promises'
import { createServer } from 'node:net'
import { join } from 'node:path'

import { bulkMethods, bulkQuota } from './bulk.js'
import {
  DEFAULT_INIT_TIMEOUT_MS, DEFAULT_WATCH_LIMIT, ERROR, MAX_CONNECTIONS, MAX_FRAME_BYTES,
  MAX_PENDING_BYTES, MAX_PENDING_REQUESTS, MAX_QUEUED_FRAMES, MAX_REQUEST_ID_BYTES,
  PROTOCOL_VERSION, rpcError,
} from './constants.js'
import { profileHash } from './identity.js'
import { createRequestDedupe } from './idempotency.js'
import { toProduct } from './product.js'
import { ensurePrivateDirectory, runtimeDirectory } from './run-dir.js'
import { fingerprint } from './values.js'

const TOKEN_BYTES = 32
const CLIENT_REQUEST_ID_BYTES = 128
const PROFILE_ID = /^[a-f0-9]{32,64}$/
const INCARNATION_ID = /^[a-f0-9]{16,64}$/

/** Serialize one JSON-RPC message as a newline-terminated NDJSON frame. */
export function encodeFrame(message) {
  return Buffer.from(`${JSON.stringify({ jsonrpc: '2.0', ...message })}\n`)
}

/** Encode a server-initiated notification frame. */
function notificationFrame(method, params) {
  return encodeFrame({ method, params })
}

/**
 * Incremental NDJSON frame decoder. `push` returns every complete frame (LF
 * excluded) plus an `overflow` flag when the pending frame exceeded the limit.
 */
export class FrameDecoder {
  constructor({ maxFrameBytes = MAX_FRAME_BYTES } = {}) {
    if (!Number.isSafeInteger(maxFrameBytes) || maxFrameBytes < 1) {
      throw new RangeError('maxFrameBytes must be a positive integer')
    }
    this.maxFrameBytes = maxFrameBytes
    this.buffer = Buffer.alloc(0)
    this.bytes = 0
  }

  reset() {
    this.buffer = Buffer.alloc(0)
    this.bytes = 0
  }

  /**
   * @param {Buffer} chunk
   * @returns {{frames: Buffer[], overflow: boolean}}
   */
  push(chunk) {
    const frames = []
    let start = 0
    while (start < chunk.length) {
      const newline = chunk.indexOf(10, start)
      const end = newline === -1 ? chunk.length : newline
      const part = chunk.subarray(start, end)
      const length = this.bytes + part.length
      if (length > this.maxFrameBytes) {
        this.reset()
        return { frames, overflow: true }
      }
      if (newline !== -1 && this.bytes === 0) {
        frames.push(part)
      } else {
        if (length > this.buffer.length) {
          const grown = Buffer.allocUnsafe(Math.min(this.maxFrameBytes, Math.max(length, 4096, this.buffer.length * 2)))
          this.buffer.copy(grown, 0, 0, this.bytes)
          this.buffer = grown
        }
        part.copy(this.buffer, this.bytes)
        this.bytes = length
        if (newline === -1) return { frames, overflow: false }
        // Copy assembled frames: this.push may reuse the buffer for a later
        // frame in the same chunk before the caller processes the array.
        frames.push(Buffer.from(this.buffer.subarray(0, this.bytes)))
        this.bytes = 0
        if (this.buffer.length > 65536) this.buffer = Buffer.alloc(0)
      }
      start = end + 1
    }
    return { frames, overflow: false }
  }
}

/** Start the Windows Owner-DACL named-pipe relay (rejects off Windows). */
export async function startWindowsPipe(options) {
  if (process.platform !== 'win32') throw new Error('app server named pipes require Windows')
  const { startNamedPipe } = await import('./windows-pipe.js')
  return startNamedPipe(options)
}

function listenOptions(listen, socketPath) {
  if (listen === undefined) return { path: socketPath }
  const match = /^tcp:\/\/127\.0\.0\.1:(\d{1,5})$/.exec(listen)
  if (!match || Number(match[1]) > 65535) throw new Error('Invalid app server listen address')
  return { host: '127.0.0.1', port: Number(match[1]), exclusive: true }
}

function positive(value, name) {
  if (!Number.isSafeInteger(value) || value < 1) throw new RangeError(`${name} must be a positive integer`)
  return value
}

function normalizeLimits(limits, channels) {
  const watchLimit = limits.watchLimit
  return {
    initTimeoutMs: positive(limits.initTimeoutMs ?? DEFAULT_INIT_TIMEOUT_MS, 'initTimeoutMs'),
    watchLimit: positive(watchLimit ?? channels[0]?.queuedLimit ?? DEFAULT_WATCH_LIMIT, 'watchLimit'),
    watchLimitOverride: watchLimit !== undefined,
    maxConnections: positive(limits.maxConnections ?? MAX_CONNECTIONS, 'maxConnections'),
    maxPendingBytes: positive(limits.maxPendingBytes ?? MAX_PENDING_BYTES, 'maxPendingBytes'),
    maxPendingRequests: positive(limits.maxPendingRequests ?? MAX_PENDING_REQUESTS, 'maxPendingRequests'),
    maxQueuedFrames: positive(limits.maxQueuedFrames ?? MAX_QUEUED_FRAMES, 'maxQueuedFrames'),
    maxRequestIdBytes: positive(limits.maxRequestIdBytes ?? MAX_REQUEST_ID_BYTES, 'maxRequestIdBytes'),
  }
}

function requireString(value, name) {
  if (typeof value !== 'string' || value.length === 0) throw new TypeError(`identity.${name} must be a non-empty string`)
  return value
}

function normalizeIdentity(identity) {
  if (identity === null || typeof identity !== 'object') throw new TypeError('startTransport requires an identity object')
  const normalized = {
    ...identity,
    profile: requireString(identity.profile, 'profile'),
    profile_id: requireString(identity.profile_id, 'profile_id'),
    profile_dir: requireString(identity.profile_dir, 'profile_dir'),
    home_dir: requireString(identity.home_dir, 'home_dir'),
    incarnation_id: requireString(identity.incarnation_id, 'incarnation_id'),
    started_at_unix_ms: Number.isFinite(identity.started_at_unix_ms) ? identity.started_at_unix_ms : Date.now(),
  }
  if (!PROFILE_ID.test(normalized.profile_id)) throw new TypeError('identity.profile_id must be 32-64 lowercase hex characters')
  if (!INCARNATION_ID.test(normalized.incarnation_id)) throw new TypeError('identity.incarnation_id must be lowercase hex')
  return normalized
}

function createContext({ product, identity, methods, capabilities, features, limits, dedupe, quota }) {
  const spec = toProduct(product)
  if (methods !== undefined && (methods === null || typeof methods !== 'object' || Array.isArray(methods))) {
    throw new TypeError('methods must be an object of handler functions')
  }
  if (features !== undefined && (features === null || typeof features !== 'object' || Array.isArray(features))) {
    throw new TypeError('features must be an object')
  }
  const channels = spec.watchChannels
  const requestDedupe = dedupe ?? (spec.dedupedMethods.length > 0
    ? createRequestDedupe({ cacheable: result => result?.outcome === undefined || result?.outcome === 'accepted' })
    : null)
  return {
    spec,
    identity: normalizeIdentity(identity),
    methods: methods ?? {},
    capabilities: Object.freeze([...new Set([...(capabilities ?? []), 'rpc.bulk'])]),
    features: Object.freeze({ ...(features ?? {}) }),
    channels,
    knownMethods: new Set([...spec.knownMethods, ...spec.fencedMethods]),
    fencedMethods: new Set(spec.fencedMethods),
    dedupedMethods: new Set(spec.dedupedMethods),
    limits: normalizeLimits(limits ?? {}, channels),
    quota: quota ?? bulkQuota(),
    dedupe: requestDedupe,
    ownsDedupe: !dedupe && requestDedupe !== null,
  }
}

/**
 * Start one app server instance.
 *
 * @param {object} options
 * @param {object} options.product normalized product spec (or raw spec)
 * @param {object} options.identity result of `createIdentity` (or equivalent)
 * @param {object} [options.methods] method handler table
 * @param {string[]} [options.capabilities] advertised capability tokens
 * @param {object} [options.features] advertised feature flags
 * @param {string} [options.listen] `tcp://127.0.0.1:<port>` for loopback TCP
 * @param {string} [options.directory] runtime directory override
 * @param {object} [options.limits] transport limits
 * @param {object} [options.dedupe] pre-created dedupe book
 * @returns {Promise<{endpoint: string, close: () => Promise<void>, directory: string}>}
 */
export async function startTransport({
  product,
  identity,
  methods,
  capabilities,
  features,
  listen,
  directory,
  limits,
  dedupe,
} = {}) {
  const spec = toProduct(product)
  const quota = bulkQuota()
  const context = createContext({ product: spec, identity, methods, capabilities, features, limits, dedupe, quota })
  const runDirectory = directory ?? runtimeDirectory({ product: spec })
  const prefix = `${profileHash(context.identity.profile_dir).slice(0, 8)}-${context.identity.incarnation_id.slice(0, 8)}`
  if (process.platform === 'win32') {
    if (listen !== undefined) throw new Error('app server on Windows requires the private named pipe')
    const pipe = await startWindowsPipe({
      product: spec,
      directory: runDirectory,
      id: prefix,
      incarnation: context.identity.incarnation_id,
      accept(socket) {
        serve(socket, { ...context, token: null })
      },
    })
    return {
      ...pipe,
      directory: runDirectory,
      close: async () => {
        await pipe.close()
        if (context.ownsDedupe) context.dedupe?.clear()
      },
    }
  }
  await ensurePrivateDirectory(runDirectory)
  const socketPath = join(runDirectory, `${prefix}.sock`)
  const options = listenOptions(listen, socketPath)
  const token = options.path ? null : randomBytes(TOKEN_BYTES).toString('hex')
  const tokenPath = token ? join(runDirectory, `${prefix}.token`) : null
  if (options.path && Buffer.byteLength(socketPath) >= (process.platform === 'darwin' ? 104 : 108)) {
    throw new Error('app server socket path exceeds the platform limit')
  }

  const sockets = new Set()
  let ready = false
  let tokenCreated = false
  const server = createServer(socket => {
    if (!ready || sockets.size >= context.limits.maxConnections) {
      socket.destroy()
      return
    }
    sockets.add(socket)
    socket.once('close', () => sockets.delete(socket))
    serve(socket, { ...context, token })
  })
  let closed
  function close() {
    ready = false
    closed ??= (async () => {
      for (const socket of sockets) socket.destroy()
      if (server.listening) await new Promise(resolveClose => server.close(resolveClose))
      if (tokenCreated) await unlink(tokenPath).catch(() => {})
      if (context.ownsDedupe) context.dedupe?.clear()
    })()
    return closed
  }
  try {
    const listening = once(server, 'listening')
    server.listen(options)
    await listening
    if (options.path) await chmod(socketPath, 0o600)
    if (token) {
      await writeFile(tokenPath, `${token}\n`, { flag: 'wx', mode: 0o600 })
      tokenCreated = true
    }
    server.on('error', () => { void close().catch(() => {}) })
    ready = true
    return {
      endpoint: options.path ? `unix://${socketPath}` : `tcp://127.0.0.1:${server.address().port}`,
      close,
      directory: runDirectory,
    }
  } catch (error) {
    await close()
    throw error
  }
}

function object(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

function serve(socket, context) {
  const { identity, methods, capabilities, features, token, limits } = context
  const controller = new AbortController()
  const cleanups = new Set()
  const decoder = new FrameDecoder({ maxFrameBytes: MAX_FRAME_BYTES })
  const textDecoder = new TextDecoder('utf-8', { fatal: true })
  let initialized = false
  let closing = false
  let writing = false
  let active = 0
  let queuedBytes = 0
  const queue = []
  const watchCounts = new Map()
  const gaps = new Map()
  const timer = setTimeout(() => socket.destroy(), limits.initTimeoutMs).unref()
  socket.on('error', () => socket.destroy())
  socket.on('close', () => {
    clearTimeout(timer)
    controller.abort()
    for (const cleanup of cleanups) {
      void Promise.resolve().then(cleanup).catch(() => {})
    }
    cleanups.clear()
    queue.length = 0
    gaps.clear()
    watchCounts.clear()
  })

  function endSocket() {
    // `destroySoon` exists on Node sockets but not everywhere (for example
    // Bun); fall back to a graceful half-close.
    if (typeof socket.destroySoon === 'function') socket.destroySoon()
    else socket.end()
  }

  function pump() {
    if (writing || socket.destroyed) return
    const entry = queue.shift()
    if (!entry) {
      if (closing) endSocket()
      return
    }
    queuedBytes -= entry.line.length
    if (entry.kind === 'watch') {
      const count = watchCounts.get(entry.channelKey) - 1
      if (count === 0) watchCounts.delete(entry.channelKey)
      else watchCounts.set(entry.channelKey, count)
    }
    if (entry.kind === 'gap') gaps.delete(entry.channelKey)
    writing = true
    // Use the socket submission time only for frames whose write succeeds. An
    // evicted watch frame never reaches this boundary.
    const submitted = entry.onWrite ? process.hrtime.bigint() : undefined
    socket.write(entry.line, error => {
      if (!error) entry.onWrite?.(submitted)
      writing = false
      pump()
    })
  }

  function collapseWatch(channel, channelKey, session, latestSeq, reason = 'overflow') {
    const gapLine = notificationFrame(channel.gapMethod, channel.gapParams({
      channel: channelKey,
      session,
      latestSeq,
      reason,
    }))
    const existing = gaps.get(channelKey)
    if (existing) {
      queuedBytes += gapLine.length - existing.line.length
      existing.line = gapLine
      return
    }
    for (let index = queue.length - 1; index >= 0; index--) {
      if (queue[index].channelKey === channelKey && queue[index].kind === 'watch') {
        queuedBytes -= queue.splice(index, 1)[0].line.length
      }
    }
    watchCounts.delete(channelKey)
    const entry = { line: gapLine, kind: 'gap', channelKey }
    gaps.set(channelKey, entry)
    queuedBytes += gapLine.length
    queue.push(entry)
  }

  function evictWatches(neededBytes) {
    while ((queuedBytes + neededBytes > limits.maxPendingBytes || queue.length >= limits.maxQueuedFrames)
      && watchCounts.size > 0) {
      const channelKey = watchCounts.keys().next().value
      let last = null
      for (let index = queue.length - 1; index >= 0; index--) {
        if (queue[index].kind === 'watch' && queue[index].channelKey === channelKey) {
          last = queue[index]
          break
        }
      }
      collapseWatch(last.channel, channelKey, last.session, last.seq)
    }
  }

  function enqueue(entry) {
    if (socket.destroyed) return
    if (entry.kind === 'control') evictWatches(entry.line.length)
    if (queuedBytes + entry.line.length > limits.maxPendingBytes || queue.length >= limits.maxQueuedFrames) {
      socket.destroy()
      return
    }
    queuedBytes += entry.line.length
    queue.push(entry)
    pump()
  }

  function notify(method, params, onWrite) {
    if (socket.destroyed || closing) return
    const line = notificationFrame(method, params)
    const channel = context.channels.find(value => value.eventMethod === method)
    if (!channel) {
      if (line.length > MAX_FRAME_BYTES + 1) socket.destroy()
      else enqueue({ line, kind: 'control' })
      return
    }
    const channelKey = channel.channelOf(params)
    const session = channel.sessionOf(params)
    const seq = channel.seqOf(params)
    const watchLimit = limits.watchLimitOverride ? limits.watchLimit : (channel.queuedLimit ?? limits.watchLimit)
    if (gaps.has(channelKey) || (watchCounts.get(channelKey) ?? 0) >= watchLimit
        || line.length > MAX_FRAME_BYTES + 1
        || queuedBytes + line.length > limits.maxPendingBytes || queue.length >= limits.maxQueuedFrames) {
      const reason = line.length > MAX_FRAME_BYTES + 1 ? 'event_too_large' : 'overflow'
      collapseWatch(channel, channelKey, session, seq, reason)
      if (queuedBytes > limits.maxPendingBytes || queue.length > limits.maxQueuedFrames) {
        // Keep the connection alive by collapsing other watches to gaps.
        evictWatches(0)
        if (queuedBytes > limits.maxPendingBytes || queue.length > limits.maxQueuedFrames) {
          socket.destroy()
          return
        }
      }
      pump()
      return
    }
    watchCounts.set(channelKey, (watchCounts.get(channelKey) ?? 0) + 1)
    enqueue({ line, kind: 'watch', channel, channelKey, session, seq, onWrite })
  }

  const client = { notify, cleanups, signal: controller.signal }

  function respond(id, result, error) {
    const field = error
      ? { error: { code: error.code, message: error.message, data: error.data } }
      : { result: result ?? null }
    const line = encodeFrame({ id, ...field })
    // The ID is already bounded, so this fixed error fits and keeps correlation.
    enqueue({
      kind: 'control',
      line: line.length <= MAX_FRAME_BYTES + 1
        ? line
        : encodeFrame({ id, error: { code: ERROR.RESPONSE_TOO_LARGE, message: 'response_too_large' } }),
    })
  }

  function checkFencing(method, params) {
    if (!context.fencedMethods.has(method)) return
    const expected = params.expected_incarnation_id
    if (expected === undefined) throw rpcError(ERROR.INVALID_PARAMS, 'invalid_params')
    if (expected !== identity.incarnation_id) throw rpcError(ERROR.INCARNATION_MISMATCH, 'incarnation_mismatch')
  }

  function dedupeInvoke(method, params, handler) {
    if (!context.dedupedMethods.has(method) || params.client_request_id === undefined) {
      return handler(params, client)
    }
    const requestId = params.client_request_id
    if (typeof requestId !== 'string' || requestId.length === 0
        || Buffer.byteLength(requestId) > CLIENT_REQUEST_ID_BYTES) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid client_request_id')
    }
    const { client_request_id: ignored, ...rest } = params
    const digest = fingerprint({ method, params: rest })
    return context.dedupe.run(requestId, digest, () => handler(params, client)).then(({ result, replayed }) => (
      replayed && object(result) ? { ...result, replayed: true } : result
    ))
  }

  function invoke(method, params) {
    const handler = Object.hasOwn(methods, method) && typeof methods[method] === 'function'
      ? methods[method]
      : undefined
    if (!handler) {
      throw rpcError(
        context.knownMethods.has(method) ? ERROR.UNSUPPORTED_CAPABILITY : ERROR.METHOD_NOT_FOUND,
        context.knownMethods.has(method) ? 'unsupported_capability' : 'method_not_found',
      )
    }
    checkFencing(method, params)
    return dedupeInvoke(method, params, handler)
  }

  const bulk = bulkMethods(client, context.quota, invoke, { methods: context.spec.bulkMethods })

  function initializeResult() {
    return {
      protocol_version: PROTOCOL_VERSION,
      server_version: context.spec.serverVersion,
      product: context.spec.product,
      display_name: context.spec.displayName,
      projection: context.spec.projection,
      ...identity,
      capabilities,
      features,
    }
  }

  function initialize(params) {
    if (params.protocol_version !== PROTOCOL_VERSION) {
      throw rpcError(ERROR.PROTOCOL_MISMATCH, 'protocol_mismatch', { protocol_version: PROTOCOL_VERSION })
    }
    if (token) {
      const received = typeof params.auth_token === 'string' ? Buffer.from(params.auth_token) : Buffer.alloc(0)
      if (received.length !== token.length || !timingSafeEqual(received, Buffer.from(token))) {
        throw rpcError(ERROR.INVALID_REQUEST, 'invalid_request')
      }
    }
    if (!object(params.client) || typeof params.client.name !== 'string' || typeof params.client.version !== 'string'
        || !params.client.name || !params.client.version) {
      throw rpcError(ERROR.INVALID_PARAMS, 'invalid_params')
    }
    initialized = true
    clearTimeout(timer)
    return initializeResult()
  }

  function receive(bytes) {
    let request
    try {
      request = JSON.parse(textDecoder.decode(bytes))
    } catch {
      respond(null, null, rpcError(ERROR.INVALID_REQUEST, 'invalid_request'))
      return
    }
    const id = request?.id
    const hasId = id !== undefined
    if (!object(request) || request.jsonrpc !== '2.0' || typeof request.method !== 'string'
        || (hasId && id !== null && !Number.isFinite(id)
          && (typeof id !== 'string' || Buffer.byteLength(id) > limits.maxRequestIdBytes))) {
      respond(null, null, rpcError(ERROR.INVALID_REQUEST, 'invalid_request'))
      return
    }
    const { method, params = {} } = request
    if (!initialized) {
      // JSON-RPC notifications never receive a response, including during the
      // handshake. Only an initialize request can complete initialization.
      if (!hasId) return
      if (method !== 'initialize') {
        respond(id, null, rpcError(ERROR.INVALID_REQUEST, 'invalid_request'))
        return
      }
    }
    if (!object(params)) {
      if (hasId) respond(id, null, rpcError(ERROR.INVALID_PARAMS, 'invalid_params'))
      return
    }
    if (!initialized) {
      try {
        respond(id, initialize(params))
      } catch (error) {
        if (error.code === ERROR.PROTOCOL_MISMATCH || (token && error.code === ERROR.INVALID_REQUEST)) {
          closing = true
        }
        respond(id, null, error)
      }
      return
    }
    if (method === 'initialize') {
      if (hasId) respond(id, null, rpcError(ERROR.INVALID_REQUEST, 'invalid_request'))
      return
    }
    // Fencing is checked before method resolution, keeping the legacy
    // mismatch error even for a known-but-unbound fenced method.
    try {
      checkFencing(method, params)
    } catch (error) {
      if (hasId) respond(id, null, error)
      return
    }
    if (method === 'ping') {
      if (hasId) {
        respond(id, {
          ok: true,
          incarnation_id: identity.incarnation_id,
          uptime_ms: Date.now() - identity.started_at_unix_ms,
        })
      }
      return
    }
    const isBulk = Object.hasOwn(bulk, method)
    const isProductMethod = !isBulk && Object.hasOwn(methods, method) && typeof methods[method] === 'function'
    if (!isBulk && !isProductMethod) {
      const known = context.knownMethods.has(method)
      if (hasId) {
        respond(id, null, rpcError(
          known ? ERROR.UNSUPPORTED_CAPABILITY : ERROR.METHOD_NOT_FOUND,
          known ? 'unsupported_capability' : 'method_not_found',
        ))
      }
      return
    }
    if (active >= limits.maxPendingRequests) {
      if (hasId) respond(id, null, rpcError(ERROR.LIMIT_EXCEEDED, 'limit_exceeded'))
      return
    }
    active++
    void Promise.resolve().then(() => {
      if (client.signal.aborted) return undefined
      return isBulk ? bulk[method](params, client) : invoke(method, params)
    }).then(result => {
      if (hasId) respond(id, result)
    }).catch(error => {
      if (hasId) respond(id, null, error instanceof Error && Number.isInteger(error.code)
        ? error
        : rpcError(ERROR.UNAVAILABLE, 'unavailable'))
    }).finally(() => { active-- })
  }

  socket.on('data', data => {
    if (closing || socket.destroyed) return
    const { frames, overflow } = decoder.push(data)
    for (const frameBytes of frames) {
      if (closing || socket.destroyed) return
      receive(frameBytes)
    }
    if (overflow) {
      closing = true
      respond(null, null, rpcError(ERROR.LIMIT_EXCEEDED, 'limit_exceeded'))
    }
  })
}
