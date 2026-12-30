/**
 * Live assistant-output state for one OpenCode directory instance.
 *
 * OpenCode streams `message.part.delta` frames and then publishes the full part
 * with `message.part.updated`; there is no native sequence or attempt object.
 * This module keeps one attempt per assistant message id (`attempt` is the
 * message id), accumulates text per part into stable blocks, emits
 * `live.started` for the first frame of an attempt, `live.reset` when the final
 * part diverges from the accumulated text, and produces the protocol's
 * turn-boundary ordering (`live.ended` immediately before `run_phase:false`).
 *
 * Every frame produced here is `{method, params}`; the session layer fans it out
 * to watches with their `watch_id`.
 */

const TEXT = 'text'
const REASONING = 'reasoning'
const MAX_BLOCKS = 256

function frame(method, params) {
  return { method, params }
}

function kindOfPart(part) {
  if (part?.type === 'text') {
    if (part.synthetic === true || part.ignored === true) return null
    return TEXT
  }
  if (part?.type === 'reasoning') return REASONING
  return null
}

/**
 * Create the live tracker. It is deliberately pure with respect to transport:
 * callers broadcast the returned frames in order.
 */
export function createLive() {
  const sessions = new Map()

  function state(sessionId) {
    let value = sessions.get(sessionId)
    if (!value) {
      value = { running: false, turn: 0, attempt: null, partKinds: new Map() }
      sessions.set(sessionId, value)
    }
    return value
  }

  function startTurn(sessionId, value) {
    if (value.running) return null
    value.running = true
    value.turn += 1
    value.attempt = null
    value.partKinds = new Map()
    return frame('run_phase', { session_id: sessionId, running: true })
  }

  function attemptFor(value, messageID) {
    if (!value.attempt || value.attempt.messageID !== messageID) {
      value.attempt = { messageID, started: false, blocks: new Map() }
    }
    return value.attempt
  }

  function blockFor(attempt, partID, kind) {
    let block = attempt.blocks.get(partID)
    if (!block) {
      if (attempt.blocks.size >= MAX_BLOCKS) return null
      block = { kind, text: '' }
      attempt.blocks.set(partID, block)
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

  function deltaFrame(sessionId, value, partID, kind, text) {
    return frame('live.delta', {
      session_id: sessionId,
      attempt: value.attempt.messageID,
      block_id: partID,
      kind,
      text,
    })
  }

  /** Begin the turn reported by a busy/retry session status. */
  function status(sessionId, statusType) {
    if (statusType !== 'busy' && statusType !== 'retry') return { frames: [], started: false }
    const value = state(sessionId)
    const startedFrameValue = startTurn(sessionId, value)
    return startedFrameValue
      ? { frames: [startedFrameValue], started: true }
      : { frames: [], started: false }
  }

  /** Accumulate one `message.part.delta` frame. */
  function delta(sessionId, { messageID, partID, text } = {}) {
    const frames = []
    const value = state(sessionId)
    const startedTurn = startTurn(sessionId, value)
    if (startedTurn) frames.push(startedTurn)
    if (typeof messageID !== 'string' || messageID.length === 0) return { frames, started: false }
    if (typeof partID !== 'string' || partID.length === 0) return { frames, started: false }
    const attempt = attemptFor(value, messageID)
    const kind = value.partKinds.get(partID) ?? TEXT
    const block = blockFor(attempt, partID, kind)
    if (!block) return { frames, started: startedTurn !== null }
    if (!attempt.started) {
      attempt.started = true
      frames.push(startedFrame(sessionId, value))
    }
    block.text += text
    frames.push(deltaFrame(sessionId, value, partID, block.kind, text))
    return { frames, started: startedTurn !== null }
  }

  /** Reconcile a `message.part.updated` frame; divergence becomes a reset. */
  function part(sessionId, partValue) {
    const kind = kindOfPart(partValue)
    if (!kind) return { frames: [], started: false }
    const value = state(sessionId)
    const currentKind = value.partKinds.get(partValue.id)
    if (currentKind === undefined || currentKind !== kind) value.partKinds.set(partValue.id, kind)
    if (!value.running) return { frames: [], started: false }
    if (typeof partValue.messageID !== 'string' || partValue.messageID.length === 0) {
      return { frames: [], started: false }
    }
    if (typeof partValue.id !== 'string' || partValue.id.length === 0) return { frames: [], started: false }
    const frames = []
    const attempt = attemptFor(value, partValue.messageID)
    if (!attempt.started) {
      attempt.started = true
      frames.push(startedFrame(sessionId, value))
    }
    const text = typeof partValue.text === 'string' ? partValue.text : ''
    const existing = attempt.blocks.get(partValue.id)
    if (!existing) {
      const block = blockFor(attempt, partValue.id, kind)
      if (!block) return { frames, started: false }
      if (text.length > 0) {
        block.text = text
        frames.push(deltaFrame(sessionId, value, partValue.id, kind, text))
      }
      return { frames, started: false }
    }
    if (existing.text.length === 0) {
      if (text.length > 0) {
        existing.text = text
        frames.push(deltaFrame(sessionId, value, partValue.id, existing.kind, text))
      }
    } else if (text.startsWith(existing.text)) {
      const rest = text.slice(existing.text.length)
      if (rest.length > 0) {
        existing.text = text
        frames.push(deltaFrame(sessionId, value, partValue.id, existing.kind, rest))
      }
    } else {
      existing.text = text
      frames.push(frame('live.reset', {
        session_id: sessionId,
        attempt: value.attempt.messageID,
        block_id: partValue.id,
        kind: existing.kind,
        text,
      }))
    }
    return { frames, started: false }
  }

  /**
   * Close the running turn. Returns no frames when no turn is running, which
   * makes a duplicated idle notification idempotent. The caller passes the
   * attempt fallback (the last settled assistant id) so `live.ended` always
   * names an attempt even for a turn that produced no stream frames.
   */
  function end(sessionId, { attempt, committed, committedSeq } = {}) {
    const value = state(sessionId)
    if (!value.running) return { frames: [], ended: false }
    const attemptId = value.attempt?.messageID ?? (typeof attempt === 'string' ? attempt : undefined)
    value.running = false
    value.attempt = null
    value.partKinds = new Map()
    const ended = { session_id: sessionId, committed: committed === true }
    if (attemptId !== undefined) ended.attempt = attemptId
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
    for (const [partID, block] of value.attempt.blocks) {
      if (block.text.length > 0) frames.push(deltaFrame(sessionId, value, partID, block.kind, block.text))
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

  return { status, delta, part, end, replay, isRunning, attemptOf, forget, clear }
}
