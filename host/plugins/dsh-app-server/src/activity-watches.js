import { createActivityBook } from '@whalerein/app-server-kit'

import { isTopLevelSession } from './session-origin.js'
import { requiredString } from './session-values.js'

const MAX_ACTIVITY_WATCHES_PER_CLIENT = 4

function turnEndCommitted(data) {
  const kind = data?.reason?.kind
  return kind === 'completed' || kind === 'max-tokens'
}

/**
 * Connection-wide session activity stream. One subscription per client
 * forwards run-phase boundaries and question updates for every top-level
 * Session without opening per-session follow iterators or streaming text.
 * The kit owns the subscription bookkeeping; DSH owns only the native event
 * mapping to RFC v1 `session.activity` kinds.
 */
export function createActivityWatches(ctx) {
  let dispose
  const book = createActivityBook({
    maxPerClient: MAX_ACTIVITY_WATCHES_PER_CLIENT,
    method: 'session.activity',
    params: ({ watch_id, payload }) => ({ watch_id, ...payload }),
    onActive() {
      dispose ??= ctx.on('session/event', (session, event) => {
        if (!session?.id || !isTopLevelSession(session)) return
        const session_id = String(session.id)
        if (event?.type === 'turn/start') {
          book.broadcast({ session_id, kind: 'turn_started' })
        } else if (event?.type === 'turn/end') {
          book.broadcast({ session_id, kind: 'turn_ended', committed: turnEndCommitted(event.data) })
        } else if (event?.type === 'session/interrupted') {
          book.broadcast({ session_id, kind: 'turn_ended', committed: false })
        }
      }, { global: true })
    },
    onIdle() {
      dispose?.()
      dispose = undefined
    },
  })

  function watch(_params, client) {
    return book.subscribe(client)
  }

  function unwatch(params, client) {
    return book.unsubscribe(client, requiredString(params.watch_id, 'watch_id'))
  }

  function notifyQuestionsChanged(sessionId) {
    book.broadcast({ session_id: String(sessionId), kind: 'questions_changed' })
  }

  function close() {
    book.close()
  }

  return { watch, unwatch, notifyQuestionsChanged, close }
}
