import { randomBytes, timingSafeEqual } from 'node:crypto'
import { once } from 'node:events'
import { chmod, lstat, mkdir, unlink, writeFile } from 'node:fs/promises'
import { createServer } from 'node:net'
import { homedir } from 'node:os'
import { join, resolve } from 'node:path'
import { ERROR, FENCED_METHODS, MAX_CONNECTIONS, MAX_FRAME_BYTES, PROTOCOL_VERSION, RpcError, SERVER_VERSION, rpcError } from './constants.js'
import { profileHash } from './identity.js'
import { bulkMethods, bulkQuota } from './bulk.js'

const KNOWN_METHODS = new Set([
  'session.list', 'session.state', 'session.history', 'session.watch', 'session.unwatch',
  'session.watch_activity', 'session.unwatch_activity',
  'session.wait_state', 'model.list', 'model.read', 'queue.read', 'approval.list',
  'approval.subscribe', 'approval.unsubscribe', 'question.list', 'question.content', 'attachment.open',
  'attachment.pull', 'attachment.close', ...FENCED_METHODS,
])
const MAX_PENDING_BYTES = 2 * MAX_FRAME_BYTES
const MAX_PENDING_REQUESTS = 64
const MAX_REQUEST_ID_BYTES = 256

export function runtimeDirectory({ env = process.env, platform = process.platform, home = homedir() } = {}) {
  if (env.DSH_APP_SERVER_RUN_DIR) return resolve(env.DSH_APP_SERVER_RUN_DIR)
  if (platform === 'win32') return join(env.LOCALAPPDATA || join(home, 'AppData', 'Local'), 'dsh-app-server', 'run')
  return platform === 'darwin'
    ? join(home, '.dsh-as')
    : join(env.XDG_RUNTIME_DIR || join(home, '.cache'), 'dsh-as')
}

export async function ensurePrivateDirectory(directory, uid = process.getuid()) {
  await mkdir(directory, { recursive: true, mode: 0o700 })
  const info = await lstat(directory)
  if (!info.isDirectory() || (info.mode & 0o7777) !== 0o700 || info.uid !== uid) {
    throw new Error('DSH app-server runtime directory must be a user-owned, non-symlink directory with mode 0700')
  }
}

function listenOptions(listen, socketPath) {
  if (listen === undefined) return { path: socketPath }
  const match = /^tcp:\/\/127\.0\.0\.1:(\d{1,5})$/.exec(listen)
  if (!match || Number(match[1]) > 65535) throw new Error('Invalid DSH app-server listen address')
  return { host: '127.0.0.1', port: Number(match[1]), exclusive: true }
}

export async function startTransport({
  identity, methods, capabilities, features, listen, directory = runtimeDirectory(),
  initTimeoutMs = 5000, watchLimit = 256,
}) {
  const quota = bulkQuota()
  capabilities = [...capabilities, 'rpc.bulk']
  const prefix = `${profileHash(identity.profile_dir).slice(0, 8)}-${identity.incarnation_id.slice(0, 8)}`
  if (process.platform === 'win32') {
    if (listen !== undefined) throw new Error('DSH App Server on Windows requires the private named pipe')
    const { startWindowsPipe } = await import('./windows-pipe.js')
    return startWindowsPipe({
      directory, id: prefix, incarnation: identity.incarnation_id,
      accept(socket) {
        serve(socket, { identity, methods, capabilities, features, token: null, initTimeoutMs, watchLimit, quota })
      },
    })
  }
  await ensurePrivateDirectory(directory)
  const socketPath = join(directory, `${prefix}.sock`)
  const options = listenOptions(listen, socketPath)
  const token = options.path ? null : randomBytes(32).toString('hex')
  const tokenPath = token ? join(directory, `${prefix}.token`) : null
  if (options.path && Buffer.byteLength(socketPath) >= (process.platform === 'darwin' ? 104 : 108)) {
    throw new Error('DSH app-server socket path exceeds the platform limit')
  }

  const sockets = new Set()
  let ready = false
  let tokenCreated = false
  const server = createServer(socket => {
    if (!ready || sockets.size >= MAX_CONNECTIONS) {
      socket.destroy()
      return
    }
    sockets.add(socket)
    socket.once('close', () => sockets.delete(socket))
    serve(socket, { identity, methods, capabilities, features, token, initTimeoutMs, watchLimit, quota })
  })
  let closed
  function close() {
    ready = false
    closed ??= (async () => {
      for (const socket of sockets) socket.destroy()
      if (server.listening) await new Promise(resolveClose => server.close(resolveClose))
      if (tokenCreated) await unlink(tokenPath)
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
    }
  } catch (error) {
    await close()
    throw error
  }
}

function object(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

function frame(value) {
  return Buffer.from(`${JSON.stringify({ jsonrpc: '2.0', ...value })}\n`)
}

function serve(socket, { identity, methods, capabilities, features, token, initTimeoutMs, watchLimit, quota }) {
  const controller = new AbortController()
  const cleanups = new Set()
  const decoder = new TextDecoder('utf-8', { fatal: true })
  let buffer = Buffer.alloc(0)
  let frameBytes = 0
  let initialized = false
  let closing = false
  let writing = false
  let active = 0
  let queuedBytes = 0
  const queue = []
  const watchCounts = new Map()
  const gaps = new Map()
  const timer = setTimeout(() => socket.destroy(), initTimeoutMs).unref()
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

  function pump() {
    if (writing || socket.destroyed) return
    const entry = queue.shift()
    if (!entry) {
      if (closing) socket.destroySoon()
      return
    }
    queuedBytes -= entry.line.length
    if (entry.watch) {
      const count = watchCounts.get(entry.watch) - 1
      if (count === 0) watchCounts.delete(entry.watch)
      else watchCounts.set(entry.watch, count)
    }
    if (entry.gap) gaps.delete(entry.gap)
    writing = true
    // Use the socket submission time only for frames whose write succeeds.
    // An evicted watch frame never reaches this boundary.
    const submitted = entry.onWrite ? process.hrtime.bigint() : undefined
    socket.write(entry.line, error => {
      if (!error) entry.onWrite?.(submitted)
      writing = false
      pump()
    })
  }

  function collapseWatch(watch, session_id, latest_seq) {
    const gapLine = frame({
      method: 'session.gap',
      params: { watch_id: watch, session_id, reason: 'overflow', latest_seq },
    })
    const existing = gaps.get(watch)
    if (existing) {
      queuedBytes += gapLine.length - existing.line.length
      existing.line = gapLine
      return
    }
    for (let index = queue.length - 1; index >= 0; index--) {
      if (queue[index].watch === watch) queuedBytes -= queue.splice(index, 1)[0].line.length
    }
    watchCounts.delete(watch)
    const entry = { line: gapLine, gap: watch }
    gaps.set(watch, entry)
    queuedBytes += gapLine.length
    queue.push(entry)
  }

  function evictWatches(neededBytes) {
    while ((queuedBytes + neededBytes > MAX_PENDING_BYTES || queue.length >= 1024) && watchCounts.size > 0) {
      const watch = watchCounts.keys().next().value
      let last = null
      for (let index = queue.length - 1; index >= 0; index--) {
        if (queue[index].watch === watch) {
          last = queue[index]
          break
        }
      }
      collapseWatch(watch, last?.session_id ?? '', last?.seq ?? 0)
    }
  }

  function enqueue(entry) {
    if (socket.destroyed) return
    if (!entry.watch) evictWatches(entry.line.length)
    if (queuedBytes + entry.line.length > MAX_PENDING_BYTES || queue.length >= 1024) {
      socket.destroy()
      return
    }
    queuedBytes += entry.line.length
    queue.push(entry)
    pump()
  }

  function notify(method, params, onWrite) {
    if (socket.destroyed || closing) return
    const line = frame({ method, params })
    if (method !== 'session.event') {
      if (line.length > MAX_FRAME_BYTES + 1) socket.destroy()
      else enqueue({ line })
      return
    }

    const watch = params.watch_id
    const gap = gaps.get(watch)
    if (gap || (watchCounts.get(watch) ?? 0) >= watchLimit || line.length > MAX_FRAME_BYTES + 1
        || queuedBytes + line.length > MAX_PENDING_BYTES || queue.length >= 1024) {
      collapseWatch(watch, params.session_id, params.seq)
      if (queuedBytes > MAX_PENDING_BYTES || queue.length > 1024) {
        // Keep the connection alive by collapsing other watches to gaps.
        evictWatches(0)
        if (queuedBytes > MAX_PENDING_BYTES || queue.length > 1024) {
          socket.destroy()
          return
        }
      }
      pump()
      return
    }
    watchCounts.set(watch, (watchCounts.get(watch) ?? 0) + 1)
    enqueue({ line, watch, session_id: params.session_id, seq: params.seq, onWrite })
  }

  const client = { notify, cleanups, signal: controller.signal }

  function respond(id, result, error) {
    const field = error
      ? { error: { code: error.code, message: error.message, data: error.data } }
      : { result: result ?? null }
    const line = frame({ id, ...field })
    // The ID is already bounded, so this fixed error fits and keeps correlation.
    enqueue({ line: line.length <= MAX_FRAME_BYTES + 1
      ? line
      : frame({ id, error: { code: ERROR.RESPONSE_TOO_LARGE, message: 'response_too_large' } }),
    })
  }

  const bulk = bulkMethods(client, quota, (method, params) => {
    const handler = Object.hasOwn(methods, method) ? methods[method] : undefined
    if (typeof handler !== 'function') throw rpcError(ERROR.UNSUPPORTED_CAPABILITY, 'unsupported_capability')
    checkIncarnation(method, params)
    return handler(params, client)
  })

  function checkIncarnation(method, params) {
    if (FENCED_METHODS.has(method) && params.expected_incarnation_id !== undefined &&
        params.expected_incarnation_id !== identity.incarnation_id) {
      throw rpcError(ERROR.INCARNATION_MISMATCH, 'incarnation_mismatch')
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
    return { protocol_version: PROTOCOL_VERSION, server_version: SERVER_VERSION, ...identity, capabilities, features }
  }

  function receive(bytes) {
    let request
    try {
      request = JSON.parse(decoder.decode(bytes))
    } catch {
      respond(null, null, rpcError(ERROR.INVALID_REQUEST, 'invalid_request'))
      return
    }
    const id = request?.id
    const hasId = id !== undefined
    if (!object(request) || request.jsonrpc !== '2.0' || typeof request.method !== 'string'
        || (hasId && id !== null && !Number.isFinite(id)
          && (typeof id !== 'string' || Buffer.byteLength(id) > MAX_REQUEST_ID_BYTES))) {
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
    try {
      checkIncarnation(method, params)
    } catch (error) {
      if (hasId) respond(id, null, error)
      return
    }
    if (method === 'ping') {
      if (hasId) respond(id, { ok: true, incarnation_id: identity.incarnation_id, uptime_ms: Date.now() - identity.started_at_unix_ms })
      return
    }
    const handler = Object.hasOwn(bulk, method) ? bulk[method]
      : Object.hasOwn(methods, method) ? methods[method] : undefined
    if (typeof handler !== 'function') {
      const error = KNOWN_METHODS.has(method)
        ? rpcError(ERROR.UNSUPPORTED_CAPABILITY, 'unsupported_capability')
        : rpcError(ERROR.METHOD_NOT_FOUND, 'method_not_found')
      if (hasId) respond(id, null, error)
      return
    }
    if (active >= MAX_PENDING_REQUESTS) {
      if (hasId) respond(id, null, rpcError(ERROR.LIMIT_EXCEEDED, 'limit_exceeded'))
      return
    }
    active++
    void Promise.resolve().then(() => {
      if (!client.signal.aborted) return handler(params, client)
    }).then(result => {
      if (hasId) respond(id, result)
    }).catch(error => {
      if (hasId) respond(id, null, error instanceof RpcError ? error : rpcError(ERROR.UNAVAILABLE, 'unavailable'))
    }).finally(() => { active-- })
  }

  socket.on('data', data => {
    for (let start = 0; start < data.length && !closing && !socket.destroyed;) {
      const newline = data.indexOf(10, start)
      const end = newline === -1 ? data.length : newline
      const part = data.subarray(start, end)
      const length = frameBytes + part.length
      if (length > MAX_FRAME_BYTES) {
        closing = true
        respond(null, null, rpcError(ERROR.LIMIT_EXCEEDED, 'limit_exceeded'))
        return
      }
      if (newline !== -1 && frameBytes === 0) {
        receive(part)
      } else {
        if (length > buffer.length) {
          const grown = Buffer.allocUnsafe(Math.min(MAX_FRAME_BYTES, Math.max(length, 4096, buffer.length * 2)))
          buffer.copy(grown, 0, 0, frameBytes)
          buffer = grown
        }
        part.copy(buffer, frameBytes)
        frameBytes = length
        if (newline === -1) return
        receive(buffer.subarray(0, frameBytes))
        frameBytes = 0
        if (buffer.length > 65536) buffer = Buffer.alloc(0)
      }
      start = end + 1
    }
  })
}
