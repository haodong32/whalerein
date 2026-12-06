import { randomUUID } from 'node:crypto'

import { ERROR, rpcError } from './constants.js'
import {
  PAGE_BUDGET, addressOf, callSignal, optionalNumber, requiredString, sessionIdOf,
} from './session-values.js'

const MAX_WATCHES_PER_CLIENT = 64

/**
 * Each subscription owns one native iterator and belongs to the client that
 * opened it. Keep the iterator, abort controller and transport cleanup together
 * so unwatch and disconnect release the same resources.
 */
export function createSessionWatches(controller) {
  const watches = new WeakMap()
  const watchEpoch = randomUUID()

  async function watch(params, client) {
    const sessionId = sessionIdOf(params)
    const fromSeq = optionalNumber(params.from_seq, 'from_seq')
    let subscriptions = watches.get(client)
    if (!subscriptions) watches.set(client, subscriptions = new Map())
    if (subscriptions.size >= MAX_WATCHES_PER_CLIENT) {
      throw rpcError(ERROR.LIMIT_EXCEEDED, 'watch limit exceeded')
    }
    const id = randomUUID()
    const stop = new AbortController()
    const signal = callSignal(client, stop)
    const iterator = controller.follow({
      address: addressOf(sessionId),
      maxMessages: 100,
      ...(params.interests?.conversation === false ? {} : { assistantStream: true }),
    }, signal)[Symbol.asyncIterator]()
    const close = () => {
      subscriptions.delete(id)
      client.cleanups.delete(close)
      stop.abort()
    }
    subscriptions.set(id, close)
    client.cleanups.add(close)
    let snapshot
    try {
      const opening = await iterator.next()
      if (opening.done || opening.value?.type !== 'snapshot' || !Number.isSafeInteger(opening.value.cursor)) {
        throw rpcError(ERROR.UNAVAILABLE, 'native watch opening missing')
      }
      snapshot = opening.value
    } catch (error) {
      close()
      await iterator.return?.()
      throw error
    }
    let seq = snapshot.cursor
    const publish = event => client.notify('session.event', { watch_id: id, session_id: sessionId, seq, event })
    const gap = reason => client.notify('session.gap', { watch_id: id, session_id: sessionId, reason, latest_seq: seq })
    // Give the RPC transport the watch ID before emitting a frame for it.
    setImmediate(async () => {
      try {
        if (signal.aborted) return
        const firstSeq = snapshot.records?.[0]?.event?.seq ?? seq
        if (fromSeq !== undefined && (fromSeq > seq || (snapshot.hasMore && fromSeq < firstSeq - 1))) {
          gap('resume_unavailable')
        }
        if (Buffer.byteLength(JSON.stringify(snapshot)) > PAGE_BUDGET) {
          gap('snapshot_too_large')
        } else {
          publish(snapshot)
        }
        for await (const event of iterator) {
          if (event.type === 'event') seq = event.event.seq
          if (Buffer.byteLength(JSON.stringify(event)) > PAGE_BUDGET) {
            gap('event_too_large')
          } else {
            publish(event)
          }
        }
        if (!signal.aborted) gap('native_watch_closed')
      } catch {
        if (!signal.aborted) gap('native_watch_unavailable')
      } finally {
        close()
        await iterator.return?.().catch(() => {})
      }
    })
    return { watch_id: id, baseline_seq: seq, live_epoch: watchEpoch }
  }

  function unwatch(params, client) {
    watches.get(client)?.get(requiredString(params.watch_id, 'watch_id'))?.()
    return { ok: true }
  }

  return { watch, unwatch }
}
