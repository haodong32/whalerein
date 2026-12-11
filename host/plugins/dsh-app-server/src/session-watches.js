import { randomUUID } from 'node:crypto'

import { ERROR, rpcError } from './constants.js'
import {
  PAGE_BUDGET, addressOf, callSignal, optionalNumber, requiredString, sessionIdOf,
} from './session-values.js'

const MAX_WATCHES_PER_CLIENT = 64
// Watch is a notification stream, not a history transfer. Keep the opening
// snapshot small enough for the Access MQTT packet path; clients load history
// through the byte-bounded paged read.
const WATCH_SNAPSHOT_BUDGET = 48 * 1024

/**
 * Each subscription owns one native iterator and belongs to the client that
 * opened it. Keep the iterator, abort controller and transport cleanup together
 * so unwatch and disconnect release the same resources.
 */
export function createSessionWatches(controller, previewTrace) {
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
    const publish = (event, onWrite) => client.notify('session.event', { watch_id: id, session_id: sessionId, seq, event }, onWrite)
    const gap = reason => client.notify('session.gap', { watch_id: id, session_id: sessionId, reason, latest_seq: seq })
    const attempts = new Set()
    let settlement
    let settlementTimer
    function emit(event, onWrite) {
      if (signal.aborted) return
      if (event.type === 'event') seq = event.event.seq
      if (Buffer.byteLength(JSON.stringify(event)) > PAGE_BUDGET) gap('event_too_large')
      else publish(event, onWrite)
    }
    function flushSettlement(attemptId) {
      if (!settlement) return
      clearTimeout(settlementTimer)
      const event = settlement
      settlement = undefined
      emit(attemptId === undefined ? event : { ...event, attempt_id: attemptId })
    }
    function forward(event) {
      const frame = event.type === 'assistant-stream' ? event.frame : undefined
      const onWrite = previewTrace?.received(frame)
      const outcome = frame?.type === 'end' ? frame.outcome : undefined
      if (settlement) {
        const sameCommit = outcome?.kind === 'committed' && outcome.eventType === 'assistant/message' &&
          outcome.seq === settlement.event.seq && attempts.has(frame.attemptId)
        flushSettlement(sameCommit ? frame.attemptId : undefined)
      }
      if (frame?.type === 'chunk') {
        if (attempts.size >= 64) attempts.clear()
        attempts.add(frame.attemptId)
      }
      if (frame?.type === 'end') attempts.delete(frame.attemptId)
      if (event.type === 'event' && event.event.type === 'assistant/message' && attempts.size) {
        // DSH emits the attempt's exact committed cursor after the durable
        // append. Hold at most one event briefly so Watch can join the two.
        settlement = event
        settlementTimer = setTimeout(flushSettlement, 70).unref()
      } else {
        emit(event, onWrite)
      }
    }
    // Give the RPC transport the watch ID before emitting a frame for it.
    setImmediate(async () => {
      try {
        if (signal.aborted) return
        const firstSeq = snapshot.records?.[0]?.event?.seq ?? seq
        if (fromSeq !== undefined && (fromSeq > seq || (snapshot.hasMore && fromSeq < firstSeq - 1))) {
          gap('resume_unavailable')
        }
        if (Buffer.byteLength(JSON.stringify(snapshot)) > WATCH_SNAPSHOT_BUDGET) {
          // The cursor and live position still establish the watch; history is
          // fetched through the bounded page path instead of a large notify.
          snapshot = { ...snapshot, records: [], hasMore: true }
        }
        if (Buffer.byteLength(JSON.stringify(snapshot)) > PAGE_BUDGET) {
          gap('snapshot_too_large')
        } else {
          publish(snapshot)
        }
        for await (const event of iterator) forward(event)
        flushSettlement()
        if (!signal.aborted) gap('native_watch_closed')
      } catch {
        if (!signal.aborted) gap('native_watch_unavailable')
      } finally {
        clearTimeout(settlementTimer)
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
