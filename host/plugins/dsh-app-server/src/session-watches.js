import { randomUUID } from 'node:crypto'

import { createWatchBook } from '@whalerein/app-server-kit'

import { ERROR, rpcError } from './constants.js'
import {
  createWatchState, projectWatchFrame, projectWatchSnapshot, resetWatchState,
} from './projector.js'
import {
  PAGE_BUDGET, addressOf, callSignal, optionalNumber, requiredString, sessionIdOf,
} from './session-values.js'

const MAX_WATCHES_PER_CLIENT = 64
const SETTLEMENT_HOLD_MS = 70
const QUESTIONS_CHANGED = 'questions.changed'

/**
 * Bridge between the native session follow stream and the RFC v1 projector.
 *
 * The kit owns the client-scoped subscription registry (limits, signals,
 * disconnect cleanup, question-change ordering). The projector owns every
 * semantic decision — revision gating, settlement hoisting, live ordering,
 * history batches. This module only passes frames through in arrival order,
 * enforces the frame byte budget, and publishes the resulting notifications.
 */
export function createSessionWatches(
  controller,
  previewTrace,
  { workspaceImages = null, resolveSessionWorkspace = null } = {},
) {
  const watchEpoch = randomUUID()
  const book = createWatchBook({ maxPerClient: MAX_WATCHES_PER_CLIENT })

  function notifyQuestionsChanged(sessionId) {
    book.questionChanged(String(sessionId), QUESTIONS_CHANGED)
  }

  async function watch(params, client) {
    const sessionId = sessionIdOf(params)
    const fromSeq = optionalNumber(params.from_seq, 'from_seq')
    // Registers the per-client limit and the disconnect cleanup before any
    // native iterator exists, so a failing opening cannot leak resources.
    const entry = book.open(client, {
      session_id: sessionId,
      from_seq: fromSeq,
      questions: params.interests?.questions === true,
    })
    const signal = callSignal(client, entry)
    const ids = { watchId: entry.id, sessionId }
    const state = createWatchState({ watchId: entry.id, sessionId })
    let iterator
    try {
      iterator = controller.follow({
        address: addressOf(sessionId),
        maxMessages: 100,
        ...(params.interests?.conversation === false ? {} : { assistantStream: true }),
      }, signal)[Symbol.asyncIterator]()
      const opening = await iterator.next()
      if (opening.done || opening.value?.type !== 'snapshot' || !Number.isSafeInteger(opening.value.cursor)) {
        throw rpcError(ERROR.UNAVAILABLE, 'native watch opening missing')
      }
      entry.setSnapshot(opening.value)
      let latestSeq = opening.value.cursor
      const workspaceRoot = workspaceImages && resolveSessionWorkspace
        ? await resolveSessionWorkspace(sessionId, signal).catch(() => null)
        : null
      let settlementTimer
      const gap = reason => {
        if (signal.aborted) return
        // Frames dropped by the bridge (byte budget, native stream failure) are
        // a projection loss: reset revision/turn/head state so a later batch is
        // not filtered by a stale gate. A resume gap needs no reset because the
        // opening snapshot re-establishes the state.
        if (reason !== 'resume_unavailable') resetWatchState(state)
        client.notify('session.gap', { watch_id: entry.id, session_id: sessionId, reason, latest_seq: latestSeq })
      }
      let writeChain = Promise.resolve()
      const write = (notifications, onWrite) => {
        if (signal.aborted || notifications.length === 0) return writeChain
        writeChain = writeChain.then(async () => {
          if (signal.aborted) return
          for (let index = 0; index < notifications.length; index += 1) {
            let note = notifications[index]
            if (
              workspaceImages &&
              note.method === 'history.messages' &&
              Array.isArray(note.params?.messages)
            ) {
              const promoted = await workspaceImages.promoteMessages(note.params.messages, sessionId, workspaceRoot, {
                maxSerializedBytes: PAGE_BUDGET - 2048,
                signal,
              })
              if (signal.aborted) return
              if (promoted !== note.params.messages) {
                note = { ...note, params: { ...note.params, messages: promoted } }
              }
            }
            if (Buffer.byteLength(JSON.stringify({ method: note.method, params: note.params })) > PAGE_BUDGET) {
              gap('event_too_large')
              continue
            }
            client.notify(note.method, note.params, index === notifications.length - 1 ? onWrite : undefined)
          }
        }).catch(() => {
          if (!signal.aborted) gap('native_watch_unavailable')
        })
        return writeChain
      }
      // The projector holds one durable assistant/message briefly so a matching
      // committed assistant-stream end can annotate it with its attempt id.
      const scheduleFlush = () => {
        if (!state.settlementPending || settlementTimer) return
        settlementTimer = setTimeout(() => {
          settlementTimer = undefined
          if (signal.aborted) return
          void write(projectWatchFrame(state, { type: 'flush' }, ids))
          scheduleFlush()
        }, SETTLEMENT_HOLD_MS)
        settlementTimer.unref?.()
      }
      const frameToProject = event => {
        if (event?.type === 'assistant-stream') return { type: 'assistant-stream', frame: event.frame }
        if (event?.type === 'event') {
          if (Number.isSafeInteger(event.event?.seq)) latestSeq = event.event.seq
          return {
            type: 'event',
            event: event.event,
            ...(event.attempt_id === undefined ? {} : { attempt_id: event.attempt_id }),
          }
        }
        return event
      }
      // Give the RPC transport the watch ID before emitting a frame for it.
      setImmediate(async () => {
        try {
          if (signal.aborted) return
          entry.ready = true
          // The opening snapshot is metadata only: history always travels
          // through the byte-bounded session.history page path, so only a
          // client already at the delivered cursor can resume without gaps.
          if (fromSeq !== undefined && fromSeq !== opening.value.cursor) gap('resume_unavailable')
          await write(projectWatchSnapshot(state, { ...opening.value, records: [], hasMore: true }, ids))
          entry.flushQuestionChange(QUESTIONS_CHANGED)
          for await (const event of iterator) {
            if (signal.aborted) break
            const frame = frameToProject(event)
            const onWrite = previewTrace?.received(frame.type === 'assistant-stream' ? frame.frame : undefined)
            await write(projectWatchFrame(state, frame, ids), onWrite)
            scheduleFlush()
          }
          if (!signal.aborted) {
            clearTimeout(settlementTimer)
            settlementTimer = undefined
            await write(projectWatchFrame(state, { type: 'flush' }, ids))
            gap('native_watch_closed')
          }
        } catch {
          if (!signal.aborted) gap('native_watch_unavailable')
        } finally {
          clearTimeout(settlementTimer)
          entry.close()
          await iterator?.return?.().catch(() => {})
        }
      })
      return { watch_id: entry.id, baseline_seq: opening.value.cursor, live_epoch: watchEpoch }
    } catch (error) {
      entry.close()
      await iterator?.return?.().catch(() => {})
      throw error
    }
  }

  function unwatch(params, client) {
    book.unwatch(client, requiredString(params.watch_id, 'watch_id'))
    return { ok: true }
  }

  return { watch, unwatch, notifyQuestionsChanged }
}
