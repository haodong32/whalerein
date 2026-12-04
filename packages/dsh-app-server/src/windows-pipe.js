import { spawn } from 'node:child_process'
import { randomBytes, timingSafeEqual } from 'node:crypto'
import { createConnection } from 'node:net'
import { createInterface } from 'node:readline'
import { fileURLToPath } from 'node:url'
import { MAX_CONNECTIONS } from './constants.js'

const PIPE_BASE = '\\\\.\\pipe\\dsh-app-server-'
const START_TIMEOUT = 5000
const STOP_TIMEOUT = 3000

export async function startWindowsPipe({ directory, id, incarnation, accept }) {
  const executable = fileURLToPath(new URL(`../bin/win32-${process.arch}/dsh-app-server-pipe.exe`, import.meta.url))
  const key = randomBytes(32)
  const child = spawn(executable, [directory, id, incarnation], {
    stdio: ['pipe', 'pipe', 'ignore'],
    windowsHide: true,
  })
  const ready = Promise.withResolvers()
  const exited = Promise.withResolvers()
  const sockets = new Set()
  let started = false
  let stopping
  const timeout = setTimeout(() => ready.reject(new Error('DSH App Server pipe startup timed out')), START_TIMEOUT).unref()

  function close() {
    stopping ??= (async () => {
      clearTimeout(timeout)
      for (const socket of sockets) socket.destroy()
      child.stdin.end()
      const kill = setTimeout(() => child.kill(), STOP_TIMEOUT).unref()
      try {
        await exited.promise
      } finally {
        clearTimeout(kill)
      }
    })()
    return stopping
  }

  function connect(slot) {
    if (sockets.size >= MAX_CONNECTIONS) return
    const socket = createConnection(PIPE_BASE + `internal-${incarnation}-${slot}`)
    const proof = Buffer.alloc(key.length)
    let offset = 0
    sockets.add(socket)
    socket.once('close', () => sockets.delete(socket))
    socket.on('error', () => socket.destroy())
    socket.setTimeout(START_TIMEOUT, () => socket.destroy())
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
      ready.resolve()
      return
    }
    const slot = /^connect ([0-9a-f]{16})$/.exec(line)?.[1]
    if (started && slot) connect(slot)
    else {
      ready.reject(new Error('Invalid response from the DSH App Server pipe component'))
      void close()
    }
  })
  child.once('close', () => {
    exited.resolve()
    ready.reject(new Error('DSH App Server pipe component stopped before startup'))
    void close()
  })
  child.on('error', () => ready.reject(new Error('Could not start the bundled DSH App Server pipe component')))
  child.stdin.on('error', () => ready.reject(new Error('Could not initialize the DSH App Server pipe component')))
  child.stdin.write(key)
  try {
    await ready.promise
    return { endpoint: `pipe://${id}`, close }
  } catch (error) {
    await close()
    throw error
  }
}
