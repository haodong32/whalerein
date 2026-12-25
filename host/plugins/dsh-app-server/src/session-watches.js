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
export function createSessionWatches(controller, previewTrace) {
  const watches = new WeakMap()
  const bySession = new Map()
  const watchEpoch = randomUUID()

  function notifyQuestionsChanged(sessionId) {
    const entries = bySession.get(sessionId)
    if (!entries) return
    for (const entry of entries) {
      if (!entry.questions || entry.signal.aborted) continue
      if (!entry.ready) {
        // The opening snapshot and RPC response are still pending; a change
        // reported now cannot be matched to a watch the client does not know.
        entry.pendingQuestionChange = true
        continue
      }
      entry.client.notify('question.changed', { watch_id: entry.id, session_id: sessionId })
    }
  }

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
    const entry = {
      id,
      client,
      signal,
      questions: params.interests?.questions === true,
      ready: false,
      pendingQuestionChange: false,
    }
    const close = () => {
      subscriptions.delete(id)
      const sessionEntries = bySession.get(sessionId)
      if (sessionEntries) {
        sessionEntries.delete(entry)
        if (sessionEntries.size === 0) bySession.delete(sessionId)
      }
      client.cleanups.delete(close)
      stop.abort()
    }
    subscriptions.set(id, close)
    let sessionEntries = bySession.get(sessionId)
    if (!sessionEntries) bySession.set(sessionId, sessionEntries = new Set())
    sessionEntries.add(entry)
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
        // From here on the transport has the watch ID and the response is
        // queued before the snapshot; flush any question change that arrived
        // during opening after the snapshot it belongs to.
        entry.ready = true
        // The opening snapshot below is delivered without records because
        // history always travels through the byte-bounded page path. Only a
        // client already at the delivered cursor can resume without missing
        // the events between its position and this baseline.
        if (fromSeq !== undefined && fromSeq !== seq) {
          gap('resume_unavailable')
        }
        // Watch establishes the live cursor; history is always transferred
        // through the byte-bounded page path, never a notification.
        snapshot = { ...snapshot, records: [], hasMore: true }
        if (Buffer.byteLength(JSON.stringify(snapshot)) > PAGE_BUDGET) {
          gap('snapshot_too_large')
        } else {
          publish(snapshot)
        }
        if (entry.pendingQuestionChange) {
          entry.pendingQuestionChange = false
          client.notify('question.changed', { watch_id: id, session_id: sessionId })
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

  return { watch, unwatch, notifyQuestionsChanged }
}
