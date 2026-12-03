// Same-user local channel for the Hub bridge.
//
// Loopback TCP plus a 32-byte shared secret in an owner-only file. The secret
// never crosses the socket; both sides prove knowledge with an HMAC. Trust on
// first enrollment pins the Hub identity; a later different Hub is rejected.

import { createHmac, timingSafeEqual } from 'node:crypto'
import { createServer } from 'node:net'
import { BRIDGE_HMAC_DOMAIN, BRIDGE_PROTOCOL, MAX_FRAME_BYTES } from './constants.js'

export function helloMac(secret, { protocol, hubId, nonce }) {
  return createHmac('sha256', Buffer.from(secret, 'hex'))
    .update(`${BRIDGE_HMAC_DOMAIN}|hello|${protocol}|${hubId}|${nonce}`)
    .digest('hex')
}

export function helloOkMac(secret, { protocol, hubId, nonce, registrationId, instanceId }) {
  return createHmac('sha256', Buffer.from(secret, 'hex'))
    .update(`${BRIDGE_HMAC_DOMAIN}|hello_ok|${protocol}|${hubId}|${nonce}|${registrationId}|${instanceId}`)
    .digest('hex')
}

export function encodeFrame(value) {
  return `${JSON.stringify(value)}\n`
}

export function parseFrame(line) {
  if (typeof line !== 'string' || line.length === 0 || line.length > MAX_FRAME_BYTES) return null
  try {
    const value = JSON.parse(line)
    return value && typeof value === 'object' && !Array.isArray(value) ? value : null
  } catch {
    return null
  }
}

function macMatches(expected, actual) {
  if (typeof actual !== 'string') return false
  const left = Buffer.from(expected, 'hex')
  const right = Buffer.from(actual, 'hex')
  return left.length === right.length && left.length > 0 && timingSafeEqual(left, right)
}

/**
 * Start the local channel.
 *
 * @param {object} options
 * @param {string} options.registrationId durable registration identity
 * @param {string} options.instanceId fresh per-process incarnation
 * @param {string} options.profile DSH profile name
 * @param {string} options.secret shared secret (hex)
 * @param {string[]} options.features proven operations
 * @param {string} options.dshVersion DSH version for diagnostics
 * @param {string} options.bridgeVersion plugin version
 * @param {object} options.arbiter approval arbiter
 * @param {() => Promise<object>} options.getWebPeer fresh authorized peer
 * @param {string|null} options.enrolledHub pinned Hub identity
 * @param {(hubId: string) => Promise<void>} options.onEnroll persist first enrollment
 * @param {() => Promise<void>} options.onRevoke withdraw access
 * @param {(line: string) => void} [options.log]
 */
export async function createChannelServer(options) {
  const {
    registrationId,
    instanceId,
    profile,
    secret,
    features,
    dshVersion,
    bridgeVersion,
    buildId,
    isReady,
    arbiter,
    getWebPeer,
    enrolledHub,
    onEnroll,
    onRevoke,
    openAttachment,
    pullAttachment,
    closeAttachment,
    log = () => {},
  } = options
  let pinnedHub = enrolledHub ?? null
  let revoked = false
  const sockets = new Set()
  const subscribers = new Set()

  const server = createServer((socket) => {
    sockets.add(socket)
    socket.setNoDelay(true)
    let buffer = ''
    let helloDone = false
    let healthOnly = false

    const send = (value) => {
      if (revoked || socket.destroyed) return
      socket.write(encodeFrame(value))
    }

    socket.on('data', (chunk) => {
      buffer += chunk.toString('utf8')
      if (buffer.length > MAX_FRAME_BYTES * 2) {
        socket.destroy()
        return
      }
      let index
      while ((index = buffer.indexOf('\n')) >= 0) {
        const line = buffer.slice(0, index)
        buffer = buffer.slice(index + 1)
        const frame = parseFrame(line)
        if (frame === null) {
          socket.destroy()
          return
        }
        if (healthOnly) return
        if (!helloDone) {
          void handleHello(frame)
        } else {
          void handleRequest(frame, send, () => {
            subscribers.add(send)
          })
        }
      }
    })

    socket.on('close', () => {
      sockets.delete(socket)
      subscribers.delete(send)
    })
    socket.on('error', () => {
      sockets.delete(socket)
      subscribers.delete(send)
    })

    async function handleHello(frame) {
      if (revoked) {
        send({ type: 'error', code: 'revoked', message: 'bridge access was withdrawn' })
        socket.destroy()
        return
      }
      if (frame.type === 'health' && buildId) {
        healthOnly = true
        const { protocol, hub_id: hubId, nonce } = frame
        const expected = helloMac(secret, { protocol, hubId, nonce: `health:${nonce}` })
        if (protocol !== BRIDGE_PROTOCOL || !/^[0-9a-f]{64}$/.test(nonce) ||
            !macMatches(expected, frame.mac)) {
          socket.destroy()
          return
        }
        let ready = false
        if (pinnedHub === null || pinnedHub === hubId) {
          try { ready = Boolean(await isReady?.()) } catch { /* DSH is still starting. */ }
        }
        const serverMac = helloOkMac(secret, {
          protocol, hubId, nonce: `health:${nonce}:${buildId}:${ready}`,
          registrationId, instanceId,
        })
        socket.end(encodeFrame({
          type: 'health_ok', build_id: buildId, ready, server_mac: serverMac,
        }))
        return
      }
      if (frame.type !== 'hello' || frame.protocol !== BRIDGE_PROTOCOL) {
        send({ type: 'error', code: 'protocol_mismatch', message: 'unsupported bridge protocol' })
        socket.destroy()
        return
      }
      if (typeof frame.hub_id !== 'string' || frame.hub_id === '' || frame.hub_id.length > 128) {
        send({ type: 'error', code: 'bad_hub', message: 'invalid Hub identity' })
        socket.destroy()
        return
      }
      const expected = helloMac(secret, {
        protocol: frame.protocol,
        hubId: frame.hub_id,
        nonce: frame.nonce ?? '',
      })
      if (!macMatches(expected, frame.mac)) {
        send({ type: 'error', code: 'unauthorized', message: 'bridge authentication failed' })
        socket.destroy()
        return
      }
      if (pinnedHub !== null && pinnedHub !== frame.hub_id) {
        send({ type: 'error', code: 'foreign_binding', message: 'this bridge is enrolled to another Hub' })
        socket.destroy()
        return
      }
      helloDone = true
      const enrolled = pinnedHub === null
      if (enrolled) {
        pinnedHub = frame.hub_id
        void Promise.resolve(onEnroll?.(frame.hub_id)).catch((error) => {
          log(`enrollment persistence failed: ${error instanceof Error ? error.message : 'unknown'}`)
        })
      }
      send({
        type: 'hello_ok',
        protocol: BRIDGE_PROTOCOL,
        server_mac: helloOkMac(secret, {
          protocol: BRIDGE_PROTOCOL,
          hubId: frame.hub_id,
          nonce: frame.nonce ?? '',
          registrationId,
          instanceId,
        }),
        registration_id: registrationId,
        instance_id: instanceId,
        profile,
        bridge_version: bridgeVersion,
        dsh_version: dshVersion,
        pid: process.pid,
        started_at_unix_ms: Date.now(),
        features,
        enrolled,
      })
    }

    async function handleRequest(frame, reply, markSubscriber) {
      if (frame.type !== 'request' || typeof frame.id !== 'number' || typeof frame.op !== 'string') {
        reply({ type: 'response', id: frame.id ?? 0, ok: false, error: { code: 'bad_request', message: 'invalid request' } })
        return
      }
      try {
        switch (frame.op) {
          case 'web_peer': {
            const peer = await getWebPeer()
            reply({
              type: 'response',
              id: frame.id,
              ok: true,
              result: {
                url: peer.url,
                origin: peer.origin,
                profile,
                instance_id: instanceId,
                registration_id: registrationId,
                bridge_version: bridgeVersion,
                dsh_version: dshVersion,
              },
            })
            return
          }
          case 'approvals_list':
            reply({ type: 'response', id: frame.id, ok: true, result: arbiter.list() })
            return
          case 'approvals_decide': {
            const result = await arbiter.decide({
              nativeId: frame.native_id,
              guard: frame.native_guard,
              version: frame.version,
              decision: frame.decision,
            })
            if (result.outcome === 'unknown') {
              reply({
                type: 'response',
                id: frame.id,
                ok: true,
                result: { outcome: 'unknown', detail: result.detail ?? 'approval is not pending' },
              })
            } else if (result.outcome === 'confirmed') {
              reply({ type: 'response', id: frame.id, ok: true, result: { outcome: 'confirmed', receipt: result.receipt } })
            } else if (result.outcome === 'expired') {
              reply({ type: 'response', id: frame.id, ok: true, result: { outcome: 'expired', receipt: result.receipt } })
            } else if (result.outcome === 'guard_changed') {
              reply({ type: 'response', id: frame.id, ok: true, result: { outcome: 'guard_changed', receipt: result.receipt } })
            } else {
              reply({ type: 'response', id: frame.id, ok: true, result: { outcome: 'already_resolved', receipt: result.receipt } })
            }
            return
          }
          case 'subscribe_approvals':
            markSubscriber()
            reply({ type: 'response', id: frame.id, ok: true, result: { subscribed: true } })
            return
          case 'revoke':
            reply({ type: 'response', id: frame.id, ok: true, result: { revoked: true } })
            revoked = true
            for (const sendFn of [...subscribers]) subscribers.delete(sendFn)
            await Promise.resolve(onRevoke?.()).catch(() => {})
            for (const socket of [...sockets]) socket.destroy()
            return
          case 'attachment_open': {
            if (typeof openAttachment !== 'function') {
              reply({ type: 'response', id: frame.id, ok: false, error: { code: 'unsupported', message: 'attachments unavailable' } })
              return
            }
            const result = await openAttachment(frame.attachment)
            reply({ type: 'response', id: frame.id, ok: true, result })
            return
          }
          case 'attachment_pull': {
            if (typeof pullAttachment !== 'function') {
              reply({ type: 'response', id: frame.id, ok: false, error: { code: 'unsupported', message: 'attachments unavailable' } })
              return
            }
            const result = await pullAttachment(frame.handle, frame.offset, frame.length)
            reply({ type: 'response', id: frame.id, ok: true, result })
            return
          }
          case 'attachment_close': {
            if (typeof closeAttachment !== 'function') {
              reply({ type: 'response', id: frame.id, ok: false, error: { code: 'unsupported', message: 'attachments unavailable' } })
              return
            }
            const result = await closeAttachment(frame.handle, frame.cancel === true)
            reply({ type: 'response', id: frame.id, ok: true, result })
            return
          }
          case 'ping':
            reply({ type: 'response', id: frame.id, ok: true, result: { ok: true } })
            return
          default:
            reply({ type: 'response', id: frame.id, ok: false, error: { code: 'unsupported', message: 'unsupported operation' } })
        }
      } catch {
        reply({ type: 'response', id: frame.id, ok: false, error: { code: 'internal', message: 'bridge operation failed' } })
      }
    }
  })

  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', () => {
      server.off('error', reject)
      resolve()
    })
  })
  const address = server.address()
  const port = typeof address === 'object' && address !== null ? address.port : 0

  return {
    port,
    addr: `127.0.0.1:${port}`,
    broadcast(event) {
      if (revoked) return
      // Only sockets that subscribed receive events; the set holds send
      // functions bound to those sockets.
      for (const sendFn of subscribers) sendFn({ type: 'event', event })
    },
    get revoked() {
      return revoked
    },
    async close() {
      revoked = true
      for (const socket of [...sockets]) socket.destroy()
      sockets.clear()
      subscribers.clear()
      await new Promise((resolve) => server.close(() => resolve()))
    },
  }
}