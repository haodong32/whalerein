/**
 * Windows Owner-DACL named-pipe client wrapper.
 *
 * Starts the product's native pipe helper, authenticates each relayed private
 * pipe with a one-time key, and hands accepted sockets to the transport. The
 * helper itself owns the public pipe, the pointer file and the DACL
 * verification; this module is only the spawn/authenticate/shutdown half.
 */

import { spawn } from 'node:child_process'
import { randomBytes, timingSafeEqual } from 'node:crypto'
import { createConnection } from 'node:net'
import { createInterface } from 'node:readline'

import { toProduct } from './product.js'

const DEFAULT_PIPE_BASE = '\\\\.\\pipe\\app-server-'
const DEFAULT_START_TIMEOUT_MS = 5000
const DEFAULT_STOP_TIMEOUT_MS = 3000
const DEFAULT_MAX_CONNECTIONS = 32
const ENDPOINT_ID = /^[a-f0-9]{8}-[a-f0-9]{8}$/
const INCARNATION = /^[a-f0-9]{16,64}$/

function failure(message) {
  return new Error(message)
}

function resolveExecutable(executable, arch) {
  const value = typeof executable === 'function' ? executable({ arch }) : executable
  if (typeof value !== 'string' || value.length === 0) {
    throw new TypeError('a Windows pipe executable path is required')
  }
  return value
}

/**
 * Start the Windows named-pipe relay for one server instance.
 *
 * @param {object} options
 * @param {string} options.directory private runtime directory
 * @param {string} options.id endpoint ID (`<profileHash8>-<incarnation8>`)
 * @param {string} options.incarnation full incarnation ID
 * @param {(socket: import('node:net').Socket) => void} options.accept relayed client socket
 * @param {object} [options.product] product spec supplying `pipeExecutable`/`pipeBase`
 * @param {string|((context: {arch: string}) => string)} [options.executable] helper path override
 * @param {string} [options.pipeBase] named-pipe prefix ending in `-`
 * @param {number} [options.startTimeoutMs]
 * @param {number} [options.stopTimeoutMs]
 * @param {number} [options.maxConnections]
 * @returns {Promise<{endpoint: string, close: () => Promise<void>}>}
 */
export async function startNamedPipe({
  product,
  directory,
  id,
  incarnation,
  accept,
  executable,
  pipeBase,
  startTimeoutMs = DEFAULT_START_TIMEOUT_MS,
  stopTimeoutMs = DEFAULT_STOP_TIMEOUT_MS,
  maxConnections = DEFAULT_MAX_CONNECTIONS,
} = {}) {
  if (process.platform !== 'win32') throw failure('app server named pipes require Windows')
  if (typeof directory !== 'string' || directory.length === 0) throw new TypeError('pipe directory is required')
  if (typeof id !== 'string' || !ENDPOINT_ID.test(id)) throw new TypeError('invalid pipe endpoint id')
  if (typeof incarnation !== 'string' || !INCARNATION.test(incarnation)) throw new TypeError('invalid pipe incarnation id')
  if (typeof accept !== 'function') throw new TypeError('pipe accept callback is required')
  const spec = product === undefined ? undefined : toProduct(product)
  const resolvedBase = pipeBase ?? spec?.pipeBase ?? DEFAULT_PIPE_BASE
  if (typeof resolvedBase !== 'string' || resolvedBase.length === 0) throw new TypeError('pipeBase must be a non-empty string')
  const resolvedExecutable = executable ?? spec?.pipeExecutable
  const key = randomBytes(32)
  const child = spawn(resolveExecutable(resolvedExecutable, process.arch), [directory, id, incarnation], {
    stdio: ['pipe', 'pipe', 'ignore'],
    windowsHide: true,
  })
  const sockets = new Set()
  let started = false
  let stopping
  let resolveReady
  let rejectReady
  let resolveExited
  const ready = new Promise((resolve, reject) => {
    resolveReady = resolve
    rejectReady = reject
  })
  const exited = new Promise(resolve => { resolveExited = resolve })
  // Avoid an unhandled rejection when startup fails before `await ready`.
  ready.catch(() => {})
  const timeout = setTimeout(() => rejectReady(failure('app server pipe startup timed out')), startTimeoutMs).unref()

  function close() {
    stopping ??= (async () => {
      clearTimeout(timeout)
      for (const socket of sockets) socket.destroy()
      child.stdin.end()
      const kill = setTimeout(() => child.kill(), stopTimeoutMs).unref()
      try {
        await exited
      } finally {
        clearTimeout(kill)
      }
    })()
    return stopping
  }

  function connect(slot) {
    if (sockets.size >= maxConnections) return
    const socket = createConnection(`${resolvedBase}internal-${incarnation}-${slot}`)
    const proof = Buffer.alloc(key.length)
    let offset = 0
    sockets.add(socket)
    socket.once('close', () => sockets.delete(socket))
    socket.on('error', () => socket.destroy())
    socket.setTimeout(startTimeoutMs, () => socket.destroy())
    function authenticate(bytes) {
      const count = Math.min(bytes.length, key.length - offset)
      bytes.copy(proof, offset, 0, count)
      offset += count
      if (offset < key.length) return
      if (!timingSafeEqual(key, proof)) {
        socket.destroy()
        return
      }
      socket.pause()
      socket.off('data', authenticate)
      socket.setTimeout(0)
      if (bytes.length > count) socket.unshift(bytes.subarray(count))
      accept(socket)
      socket.resume()
    }
    socket.on('data', authenticate)
  }

  const output = createInterface({ input: child.stdout, crlfDelay: Infinity })
  output.on('line', line => {
    if (stopping) return
    if (!started && line === 'ready') {
      started = true
      clearTimeout(timeout)
      resolveReady()
      return
    }
    const slot = /^connect ([0-9a-f]{16})$/.exec(line)?.[1]
    if (started && slot) connect(slot)
    else {
      rejectReady(failure('Invalid response from the app server pipe component'))
      void close()
    }
  })
  child.once('close', () => {
    resolveExited()
    rejectReady(failure('app server pipe component stopped before startup'))
    void close()
  })
  child.on('error', () => rejectReady(failure('Could not start the bundled app server pipe component')))
  child.stdin.on('error', () => rejectReady(failure('Could not initialize the app server pipe component')))
  child.stdin.write(key)
  try {
    await ready
    return { endpoint: `pipe://${id}`, close }
  } catch (error) {
    await close()
    throw error
  }
}

/** Alias kept for products that treat the wrapper as a transport entry point. */
export const startWindowsPipe = startNamedPipe
