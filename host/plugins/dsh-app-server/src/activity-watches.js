import { randomUUID } from 'node:crypto'

import { ERROR, rpcError } from './constants.js'
import { requiredString } from './session-values.js'

const MAX_ACTIVITY_WATCHES_PER_CLIENT = 4

function turnEndCommitted(data) {
  const kind = data?.reason?.kind
  return kind === 'completed' || kind === 'max-tokens'
}

function isTopLevelSession(session) {
  const origin = session?.header?.origin
  return origin !== 'subagent' && origin !== 'side'
}

/**
 * Connection-wide session activity stream. One subscription per client
 * forwards run-phase boundaries and question updates for every top-level
 * Session without opening per-session follow iterators or streaming text.
 */
export function createActivityWatches(ctx) {
  const subscriptions = new Map()
  let dispose

  function broadcast(payload) {
    for (const [watch_id, entry] of subscriptions) {
      if (entry.client.signal.aborted) continue
      entry.client.notify('session.activity', { watch_id, ...payload })
    }
  }

  function ensureListening() {
    dispose ??= ctx.on('session/event', (session, event) => {
      if (subscriptions.size === 0 || !session?.id || !isTopLevelSession(session)) return
      const session_id = String(session.id)
      if (event?.type === 'turn/start') {
        broadcast({ session_id, kind: 'turn_started' })
      } else if (event?.type === 'turn/end') {
        broadcast({ session_id, kind: 'turn_ended', committed: turnEndCommitted(event.data) })
      } else if (event?.type === 'session/interrupted') {
        broadcast({ session_id, kind: 'turn_ended', committed: false })
      }
    }, { global: true })
  }

  function releaseIfIdle() {
    if (subscriptions.size === 0 && dispose) {
      const stop = dispose
      dispose = undefined
      stop()
    }
  }

  function watch(_params, client) {
    let count = 0
    for (const entry of subscriptions.values()) {
      if (entry.client === client) count += 1
    }
    if (count >= MAX_ACTIVITY_WATCHES_PER_CLIENT) {
      throw rpcError(ERROR.LIMIT_EXCEEDED, 'activity watch limit exceeded')
    }
    ensureListening()
    const watch_id = randomUUID()
    const cleanup = () => {
      subscriptions.delete(watch_id)
      client.cleanups.delete(cleanup)
      releaseIfIdle()
    }
    subscriptions.set(watch_id, { client, cleanup })
    client.cleanups.add(cleanup)
    return { watch_id }
  }

  function unwatch(params, client) {
    const watch_id = requiredString(params.watch_id, 'watch_id')
    const entry = subscriptions.get(watch_id)
    if (entry?.client === client) entry.cleanup()
    return { ok: true }
  }

  function notifyQuestionsChanged(sessionId) {
    if (subscriptions.size === 0) return
    broadcast({ session_id: String(sessionId), kind: 'questions_changed' })
  }

  function close() {
    for (const entry of [...subscriptions.values()]) entry.cleanup()
    releaseIfIdle()
  }

  return { watch, unwatch, notifyQuestionsChanged, close }
}
