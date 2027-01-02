/**
 * Live assistant-output state for one OpenCode v2 location instance.
 *
 * OpenCode v2 streams explicit `session.text.delta` / `session.text.ended` and
 * `session.reasoning.delta` / `session.reasoning.ended` events keyed by
 * `(assistantMessageID, ordinal)`. This module keeps one attempt per assistant
 * message id, accumulates text per block into stable blocks, emits
 * `live.started` for the first frame of an attempt, `live.reset` when an ended
 * block diverges from accumulated deltas, and produces the protocol's
 * turn-boundary ordering (`live.ended` immediately before `run_phase:false`).
 */

const TEXT = 'text'
const REASONING = 'reasoning'
const MAX_BLOCKS = 256

function frame(method, params) {
  return { method, params }
}

function normalizeKind(kind) {
  if (kind === REASONING) return REASONING
  if (kind === TEXT) return TEXT
  return null
}

/**
 * Create the live tracker. Pure with respect to transport: callers broadcast
 * the returned frames in order.
 */
export function createLive() {
  const sessions = new Map()

  function state(sessionId) {
    let value = sessions.get(sessionId)
    if (!value) {
      value = { running: false, turn: 0, attempt: null }
      sessions.set(sessionId, value)
    }
    return value
  }

  function startTurn(sessionId, value) {
    if (value.running) return null
    value.running = true
    value.turn += 1
    value.attempt = null
    return frame('run_phase', { session_id: sessionId, running: true })
  }

  function attemptFor(value, messageID) {
    if (!value.attempt || value.attempt.messageID !== messageID) {
      value.attempt = { messageID, started: false, blocks: new Map() }
    }
    return value.attempt
  }

  function blockFor(attempt, blockID, kind) {
    let block = attempt.blocks.get(blockID)
    if (!block) {
      if (attempt.blocks.size >= MAX_BLOCKS) return null
      block = { kind, text: '' }
      attempt.blocks.set(blockID, block)
    }
    return block
  }

  function startedFrame(sessionId, value) {
    return frame('live.started', {
      session_id: sessionId,
      attempt: value.attempt.messageID,
      turn: value.turn,
      step: 1,
    })
  }

  function deltaFrame(sessionId, value, blockID, kind, text) {
    return frame('live.delta', {
      session_id: sessionId,
      attempt: value.attempt.messageID,
      block_id: blockID,
      kind,
      text,
    })
  }

  /** Begin the turn reported by `session.execution.started`. */
  function start(sessionId) {
    const value = state(sessionId)
    const startedFrameValue = startTurn(sessionId, value)
    return startedFrameValue
      ? { frames: [startedFrameValue], started: true }
      : { frames: [], started: false }
  }

  /** Accumulate one `session.text.delta` or `session.reasoning.delta` frame. */
  function delta(sessionId, { messageID, blockID, kind = TEXT, text } = {}) {
    const resolvedKind = normalizeKind(kind)
    if (!resolvedKind || typeof text !== 'string' || text.length === 0) return { frames: [], started: false }
    const frames = []
    const value = state(sessionId)
    const startedTurn = startTurn(sessionId, value)
    if (startedTurn) frames.push(startedTurn)
    if (typeof messageID !== 'string' || messageID.length === 0) return { frames, started: startedTurn !== null }
    if (typeof blockID !== 'string' || blockID.length === 0) return { frames, started: startedTurn !== null }
    const attempt = attemptFor(value, messageID)
    const block = blockFor(attempt, blockID, resolvedKind)
    if (!block) return { frames, started: startedTurn !== null }
    if (!attempt.started) {
      attempt.started = true
      frames.push(startedFrame(sessionId, value))
    }
    block.text += text
    frames.push(deltaFrame(sessionId, value, blockID, block.kind, text))
    return { frames, started: startedTurn !== null }
  }

  /** Reconcile one `session.text.ended` or `session.reasoning.ended` frame. */
  function reconcile(sessionId, { messageID, blockID, kind = TEXT, text } = {}) {
    const resolvedKind = normalizeKind(kind)
    if (!resolvedKind) return { frames: [], started: false }
    const value = state(sessionId)
    if (!value.running) return { frames: [], started: false }
    if (typeof messageID !== 'string' || messageID.length === 0) return { frames: [], started: false }
    if (typeof blockID !== 'string' || blockID.length === 0) return { frames: [], started: false }
    const finalText = typeof text === 'string' ? text : ''
    const frames = []
    const attempt = attemptFor(value, messageID)
    if (!attempt.started) {
      attempt.started = true
      frames.push(startedFrame(sessionId, value))
    }
    const existing = attempt.blocks.get(blockID)
    if (!existing) {
      const block = blockFor(attempt, blockID, resolvedKind)
      if (!block) return { frames, started: false }
      if (finalText.length > 0) {
        block.text = finalText
        frames.push(deltaFrame(sessionId, value, blockID, resolvedKind, finalText))
      }
      return { frames, started: false }
    }
    if (existing.text.length === 0) {
      if (finalText.length > 0) {
        existing.text = finalText
        frames.push(deltaFrame(sessionId, value, blockID, existing.kind, finalText))
      }
    } else if (finalText.startsWith(existing.text)) {
      const rest = finalText.slice(existing.text.length)
      if (rest.length > 0) {
        existing.text = finalText
        frames.push(deltaFrame(sessionId, value, blockID, existing.kind, rest))
      }
    } else {
      existing.text = finalText
      frames.push(frame('live.reset', {
        session_id: sessionId,
        attempt: value.attempt.messageID,
        block_id: blockID,
        kind: existing.kind,
        text: finalText,
      }))
    }
    return { frames, started: false }
  }

  /**
   * Close the running turn. Returns no frames when no turn is running, making
   * duplicated execution-end / idle notifications idempotent.
   */
  function end(sessionId, { attempt, committed, committedSeq } = {}) {
    const value = state(sessionId)
    if (!value.running) return { frames: [], ended: false }
    // `live.ended` is the single authoritative turn outcome and the adapter
    // requires a non-empty attempt. A turn can end before any assistant
    // attempt was streamed (immediate Stop, early failure), so synthesize a
    // stable per-turn id like DSH does instead of omitting the field.
    const attemptId =
      value.attempt?.messageID
      ?? (typeof attempt === 'string' && attempt.length > 0 ? attempt : `turn:${value.turn}`)
    value.running = false
    value.attempt = null
    const ended = { session_id: sessionId, attempt: attemptId, committed: committed === true }
    if (Number.isSafeInteger(committedSeq)) ended.committed_seq = committedSeq
    return {
      frames: [
        frame('live.ended', ended),
        frame('run_phase', { session_id: sessionId, running: false }),
      ],
      ended: true,
    }
  }

  /** Frames that replay the in-flight attempt for a newly opened watch. */
  function replay(sessionId) {
    const value = sessions.get(sessionId)
    if (!value?.running || !value.attempt) return []
    const frames = [startedFrame(sessionId, value)]
    for (const [blockID, block] of value.attempt.blocks) {
      if (block.text.length > 0) frames.push(deltaFrame(sessionId, value, blockID, block.kind, block.text))
    }
    return frames
  }

  function isRunning(sessionId) {
    return sessions.get(sessionId)?.running === true
  }

  function attemptOf(sessionId) {
    return sessions.get(sessionId)?.attempt?.messageID
  }

  function forget(sessionId) {
    sessions.delete(sessionId)
  }

  function clear() {
    sessions.clear()
  }

  return { start, delta, reconcile, end, replay, isRunning, attemptOf, forget, clear }
}
