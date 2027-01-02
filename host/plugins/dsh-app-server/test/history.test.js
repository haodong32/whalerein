import assert from 'node:assert/strict'
import test from 'node:test'

import { createProjection, observeEvent, projectMessages } from '../src/projector.js'
import {
  HISTORY_LIMITS,
  HISTORY_PROJECTION_ID,
  HistoryCursorError,
  HistoryTooLargeError,
  aggregateTurns,
  buildHistoryPage,
  byteBudgetFor,
  createProjectedCursor,
  encodeProjectedCursor,
  estimatedMessageBytes,
  parseProjectedCursor,
  retainNewest,
  startsOnTurnBoundary,
  unresolvedRetryTurns,
} from '../src/history.js'

function event(type, data, seq) {
  return { type, seq, time: 0, data }
}

function rows(entries) {
  return entries.map(([firstSeq, lastSeq, id]) => ({
    firstSeq,
    lastSeq,
    message: {
      message_id: id,
      role: 'assistant',
      authored_at_unix_ms: 0,
      text: '',
    },
  }))
}

const messageIds = entries => entries.map(entry => entry.message.message_id)

// ---------------------------------------------------------------------------
// Turn folding
// ---------------------------------------------------------------------------

test('aggregate_turns_folds_multi_tool_assistant_turn_into_one_message', () => {
  const events = [
    event('user/message', {
      id: 'u1',
      source: { kind: 'user' },
      content: [{ type: 'text', text: 'check status' }],
    }, 1),
    event('turn/start', { turn: 1 }, 2),
    event('assistant/message', {
      message: {
        id: 'a1',
        content: [
          { type: 'reasoning', text: 'checking git' },
          { type: 'tool-call', id: 'c1', name: 'bash', arguments: { command: 'git status' } },
        ],
      },
    }, 3),
    event('tool/result', {
      callId: 'c1',
      message: { source: { callId: 'c1' }, content: [{ type: 'text', text: 'clean' }] },
    }, 4),
    event('assistant/message', {
      message: { id: 'a2', content: [{ type: 'text', text: 'Working tree is clean.' }] },
    }, 5),
    event('turn/end', { turn: 1 }, 6),
  ]
  const aggregated = aggregateTurns(events, createProjection())
  assert.equal(aggregated.length, 2)
  assert.equal(aggregated[0].message.role, 'user')
  assert.equal(aggregated[0].message.message_id, 'u1')
  const turn = aggregated[1]
  assert.equal(turn.firstSeq, 3)
  assert.equal(turn.lastSeq, 5)
  assert.equal(turn.message.role, 'assistant')
  assert.equal(turn.message.message_id, 'a2')
  assert.equal(turn.message.authored_at_unix_ms, 0)
  assert.equal(turn.message.text, 'Working tree is clean.')
  assert.equal(turn.message.blocks.length, 3)
  assert.equal(turn.message.blocks[0].type, 'reasoning')
  assert.equal(turn.message.blocks[1].type, 'tool_activity')
  assert.equal(turn.message.blocks[1].call_id, 'c1')
  assert.equal(turn.message.blocks[1].name, 'bash')
  assert.equal(turn.message.blocks[1].outcome, 'succeeded')
  assert.deepEqual(turn.message.blocks[1].result, [{ type: 'text', text: 'clean' }])
  assert.deepEqual(turn.message.blocks[2], { type: 'text', text: 'Working tree is clean.' })
})

test('aggregate_turns splits turns on turn/start boundaries and joins text parts', () => {
  const events = [
    event('assistant/message', {
      message: { id: 'a1', content: [{ type: 'text', text: 'first' }] },
    }, 1),
    event('turn/start', { turn: 1 }, 2),
    event('assistant/message', {
      message: { id: 'a2', content: [{ type: 'text', text: 'second' }] },
    }, 3),
    // A notice always closes the open assistant turn.
    event('llm/retry', { retryId: 'r1', turn: 1 }, 4),
    event('assistant/message', {
      message: { id: 'a3', content: [{ type: 'text', text: ' third ' }, { type: 'text', text: 'fourth' }] },
    }, 5),
    event('turn/end', { turn: 1, reason: { kind: 'max-tokens' } }, 6),
    event('assistant/message', {
      message: { id: 'a4', content: [{ type: 'text', text: 'dangling' }] },
    }, 7),
  ]
  const aggregated = aggregateTurns(events, createProjection())
  // The max-tokens turn boundary also cancels the scheduled retry.
  assert.deepEqual(messageIds(aggregated), [
    'a1', 'a2', 'notice-4', 'a3', 'notice-6', 'notice-retry-cancelled-6-r1', 'a4',
  ])
  // Content blocks join without a separator; separate assistant rows join
  // with a blank line.
  const third = aggregated[3]
  assert.equal(third.firstSeq, 5)
  assert.equal(third.lastSeq, 5)
  assert.equal(third.message.text, ' third fourth')
  // A turn made only of tool rows falls back to a turn-scoped message id.
  const toolOnly = aggregateTurns([
    event('tool/call', { callId: 'c1', name: 'bash', arguments: { command: 'ls' } }, 1),
    event('turn/end', { turn: 1 }, 2),
  ], createProjection())
  assert.equal(toolOnly.length, 1)
  assert.equal(toolOnly[0].message.message_id, 'turn-1')
  assert.equal(toolOnly[0].message.role, 'assistant')
  // Invalid native events are skipped rather than crashing the fold.
  assert.deepEqual(aggregateTurns([{ seq: 1 }, null], createProjection()), [])
  assert.deepEqual(aggregateTurns(undefined, createProjection()), [])
})

test('aggregate_turns merges tool activity by call id', () => {
  const events = [
    event('tool/ptc-dispatch-start', {
      subCallId: 'sub-1',
      name: '',
      arguments: { questions: [{ id: 'q1', question: 'Pick one' }] },
    }, 1),
    event('tool/ptc-dispatch', {
      subCallId: 'sub-1',
      name: 'ask_user_question',
      arguments: { questions: [{ id: 'q1', question: 'Pick one' }] },
      content: [{ type: 'text', text: 'answer' }],
    }, 2),
    event('tool/call', { callId: '', name: 'bash', arguments: { command: 'ls' } }, 3),
    event('tool/call', { callId: '', name: 'bash', arguments: { command: 'pwd' } }, 4),
    event('turn/end', {}, 5),
  ]
  const aggregated = aggregateTurns(events, createProjection())
  assert.equal(aggregated.length, 1)
  const blocks = aggregated[0].message.blocks
  assert.equal(blocks.length, 3)
  const merged = blocks.find(block => block.call_id === 'sub-1')
  assert.equal(merged.name, 'ask_user_question')
  assert.deepEqual(merged.stages, ['execution', 'settlement'])
  assert.deepEqual(merged.questions, [{ id: 'q1', question: 'Pick one', multi_select: false }])
  assert.deepEqual(merged.result, [{ type: 'text', text: 'answer' }])
  // Empty call ids never merge, so both calls stay distinct.
  assert.equal(blocks.filter(block => block.call_id === '').length, 2)
  // A later argument summary fills an earlier placeholder-less activity.
  const summaries = aggregateTurns([
    event('tool/call', { callId: 'c9', name: 'unknown_tool' }, 1),
    event('tool/call', { callId: 'c9', name: 'bash', arguments: { command: 'ls -la' } }, 2),
    event('turn/end', {}, 3),
  ], createProjection())
  assert.equal(summaries[0].message.blocks[0].summary, 'ls -la')
})

// ---------------------------------------------------------------------------
// Projected cursor
// ---------------------------------------------------------------------------

test('projected cursors round-trip and reject malformed encodings', () => {
  const cursor = createProjectedCursor({ head: 5, before: 2, emitted: 0 })
  assert.deepEqual(cursor, { head: 5, before: 2, emitted: 0 })
  assert.equal(encodeProjectedCursor(cursor), 'dsh-projected:5:2:0')
  assert.deepEqual(parseProjectedCursor('dsh-projected:5:2:0'), cursor)
  assert.deepEqual(parseProjectedCursor('dsh-projected:0:1:3'), { head: 0, before: 1, emitted: 3 })
  // Plain positions are not projected cursors.
  assert.equal(parseProjectedCursor('seq:5'), null)
  assert.equal(parseProjectedCursor('history-start'), null)
  assert.equal(parseProjectedCursor(undefined), null)
  assert.equal(parseProjectedCursor(42), null)
  for (const malformed of [
    'dsh-projected:',
    'dsh-projected:1:2',
    'dsh-projected:1:2:3:4',
    'dsh-projected:x:2:0',
    'dsh-projected:-1:2:0',
    'dsh-projected:2:0:0',
    'dsh-projected:2:4:0',
    'dsh-projected:9007199254740993:2:0',
  ]) {
    assert.throws(() => parseProjectedCursor(malformed), HistoryCursorError, malformed)
  }
})

test('reverse_projection_keeps_newest_and_resumes_at_retained_boundary', () => {
  const page = rows([[1, 1, 'user'], [2, 2, 'tool'], [3, 3, 'reply']])
  const next = retainNewest(page, 2, 0, 5, null)
  assert.deepEqual(page.map(entry => entry.firstSeq), [2, 3])
  assert.deepEqual(parseProjectedCursor(next), { head: 5, before: 2, emitted: 0 })
})

test('reverse_projection_deduplicates_a_split_event_across_pages', () => {
  const all = rows([[1, 1, 'user'], [2, 2, 'one'], [2, 2, 'two'], [2, 2, 'three']])
  let previous = null
  const observed = []
  for (;;) {
    const page = all.map(entry => ({ ...entry, message: { ...entry.message } }))
    if (previous !== null) {
      const kept = page.filter(entry => entry.lastSeq < previous.before)
      const available = (() => {
        let count = 0
        for (let index = kept.length - 1; index >= 0; index -= 1) {
          if (kept[index].lastSeq !== previous.before - 1) break
          count += 1
        }
        return count
      })()
      assert.ok(available >= previous.emitted)
      kept.length -= previous.emitted
      page.length = 0
      page.push(...kept)
    }
    const next = retainNewest(page, 1, 0, 7, previous)
    observed.push(...messageIds(page))
    if (next === null) break
    previous = parseProjectedCursor(next)
  }
  assert.deepEqual(observed, ['three', 'two', 'one', 'user'])
})

test('retain_newest_trims_oldest_when_max_bytes_is_exceeded', () => {
  const page = [
    {
      firstSeq: 1,
      lastSeq: 1,
      message: { message_id: 'old', role: 'user', authored_at_unix_ms: 0, text: 'a'.repeat(3500) },
    },
    {
      firstSeq: 2,
      lastSeq: 5,
      message: {
        message_id: 'newest', role: 'assistant', authored_at_unix_ms: 0, text: 'b'.repeat(3500),
      },
    },
  ]
  const next = retainNewest(page, 10, 5 * 1024, 5, null)
  assert.equal(page.length, 1)
  assert.equal(page[0].message.message_id, 'newest')
  assert.deepEqual(parseProjectedCursor(next), { head: 5, before: 2, emitted: 0 })
  // An empty page has no continuation; a page that fits is left untouched.
  assert.equal(retainNewest([], 10, 0, 5, null), null)
  const small = rows([[1, 1, 'a']])
  assert.equal(retainNewest(small, 10, 0, 1, null), null)
  assert.deepEqual(messageIds(small), ['a'])
  // A string cursor is accepted as the previous continuation, and its emitted
  // count accumulates when the retained window still begins inside the event.
  const replay = rows([[2, 3, 'x'], [3, 3, 'y']])
  const encodedPrevious = encodeProjectedCursor({ head: 3, before: 4, emitted: 1 })
  const replayCursor = retainNewest(replay, 1, 0, 3, encodedPrevious)
  assert.deepEqual(parseProjectedCursor(replayCursor), { head: 3, before: 4, emitted: 2 })
  assert.deepEqual(messageIds(replay), ['y'])
})

// ---------------------------------------------------------------------------
// Budgeting and boundary helpers
// ---------------------------------------------------------------------------

test('byte_budget_for reserves 4/5 of the page with a 4 KiB floor', () => {
  assert.equal(byteBudgetFor(0), Number.POSITIVE_INFINITY)
  assert.equal(byteBudgetFor(1000), 4 * 1024)
  assert.equal(byteBudgetFor(100 * 1024), 80 * 1024)
  assert.equal(byteBudgetFor(5 * 1024), 4 * 1024)
})

test('estimated_message_bytes counts UTF-8 bytes of every block kind', () => {
  const message = {
    message_id: 'm',
    role: 'assistant',
    authored_at_unix_ms: 0,
    text: 'hi',
    blocks: [
      { type: 'text', text: 'ab' },
      {
        type: 'tool_activity',
        call_id: 'c',
        name: 'n',
        summary: 's',
        progress: 'p',
        failure_code: 'f',
        stages: ['preparation'],
        result: [
          { type: 'text', text: 'r' },
          { type: 'attachment', media_type: 'x', name: 'y', size: 0, available: false, native: null },
        ],
        outcome: 'succeeded',
        questions: [{ id: 'q', question: 'question' }],
      },
      { type: 'notice', category: 'retry', state: 'scheduled', summary: 'sum' },
      { type: 'reasoning', text: '界' },
      {
        type: 'attachment',
        media_type: 'text/plain',
        name: 'n.txt',
        size: 0,
        available: false,
        native: null,
      },
    ],
  }
  // 128 + message_id(1) + role(9) + text(2) = 140
  // text block 64 + 2; tool activity 64 + 1 + 1 + 1 + 1 + 1 + (1 + 32);
  // notice 64 + 3; reasoning 64 + 3; attachment 64 + 5 + 10 + 64.
  assert.equal(estimatedMessageBytes(message), 140 + 66 + 102 + 67 + 67 + 143)
  // Missing optional members contribute nothing.
  assert.equal(estimatedMessageBytes({
    message_id: 'm', role: 'b', text: '', blocks: [{ type: 'future_block' }],
  }), 128 + 1 + 1 + 64)
  assert.equal(estimatedMessageBytes({ message_id: 'm', role: 'b', text: '' }), 130)
})

test('starts_on_turn_boundary_ignores_internal_context_user_messages', () => {
  const make = (type, data) => event(type, data, 1)
  assert.equal(startsOnTurnBoundary([]), true)
  assert.equal(startsOnTurnBoundary(undefined), true)
  assert.equal(startsOnTurnBoundary([make('turn/start', {})]), true)
  assert.equal(startsOnTurnBoundary([make('user/message', { source: { kind: 'user' } })]), true)
  assert.equal(startsOnTurnBoundary([make('user/message', { source: { kind: 'todo-reminder' } })]),
    false)
  assert.equal(startsOnTurnBoundary([make('user/message', { source: { kind: 'runtime-context' } })]),
    false)
  assert.equal(startsOnTurnBoundary([make('user/message', {})]), false)
  assert.equal(startsOnTurnBoundary([make('assistant/message', {})]), false)
})

test('unresolved_retry_turns finds settlements without an in-page turn start', () => {
  const events = [
    event('turn/start', { turn: 1 }, 1),
    event('step/end', { turn: 1, step: 2 }, 2),
    event('user/message', { source: { kind: 'user' } }, 3),
    event('step/end', { turn: 2, step: 1 }, 4),
    event('turn/end', { turn: 2 }, 5),
    event('step/end', {}, 6),
    event('turn/start', {}, 7),
  ]
  assert.deepEqual([...unresolvedRetryTurns(events)], [2, null])
  assert.deepEqual([...unresolvedRetryTurns(undefined)], [])
})

test('history limits expose the native paging bounds', () => {
  assert.deepEqual(HISTORY_LIMITS, {
    RETRY_SEED_PAGE_LIMIT: 200,
    RAW_BATCH_LIMIT: 200,
    MAX_RAW_BATCHES: 6,
    MAX_TURN_BATCHES: 128,
    MAX_TURN_CHASE_BYTES: 8 * 1024 * 1024,
  })
  assert.equal(Object.isFrozen(HISTORY_LIMITS), true)
  assert.equal(HISTORY_PROJECTION_ID, 'whalerein/app-server/v1')
})

// ---------------------------------------------------------------------------
// Page assembly
// ---------------------------------------------------------------------------

const userEvents = count => Array.from({ length: count }, (_, index) => event('user/message', {
  id: `u${index + 1}`, source: { kind: 'user' }, content: [{ type: 'text', text: `m${index + 1}` }],
}, index + 1))

test('build_history_page returns normalized messages for a forward read', () => {
  const events = [
    ...userEvents(2),
    event('assistant/message', {
      message: { id: 'a1', content: [{ type: 'text', text: 'reply' }] },
    }, 3),
  ]
  const page = buildHistoryPage({
    events,
    projection: createProjection(),
    limit: 10,
    headSeq: 3,
    nextCursor: undefined,
    hasMore: false,
    projectionWindows: false,
  })
  assert.equal(page.projection_id, 'whalerein/app-server/v1')
  assert.equal(page.head_seq, 3)
  assert.deepEqual(messageIds(page.messages.map(message => ({ message }))), ['u1', 'u2', 'a1'])
  assert.equal(page.has_more, false)
  assert.equal(page.next_cursor, undefined)
  // Default limit/head inputs still produce a valid empty page.
  const empty = buildHistoryPage({ events: [], limit: undefined, hasMore: false })
  assert.deepEqual(empty.messages, [])
  assert.equal(empty.head_seq, undefined)
})

test('build_history_page trims a reverse page to the message limit', () => {
  const events = userEvents(5)
  const page = buildHistoryPage({
    events,
    projection: createProjection(),
    limit: 2,
    headSeq: 5,
    nextCursor: 'seq:4',
    hasMore: true,
    projectionWindows: true,
  })
  assert.deepEqual(page.messages.map(message => message.message_id), ['u4', 'u5'])
  assert.equal(page.has_more, true)
  const cursor = parseProjectedCursor(page.next_cursor)
  assert.deepEqual(cursor, { head: 5, before: 4, emitted: 0 })
})

test('build_history_page trims a reverse page to the byte budget', () => {
  const events = [
    event('user/message', {
      id: 'old', source: { kind: 'user' }, content: [{ type: 'text', text: 'a'.repeat(3500) }],
    }, 1),
    event('user/message', {
      id: 'newest', source: { kind: 'user' }, content: [{ type: 'text', text: 'b'.repeat(3500) }],
    }, 2),
  ]
  const page = buildHistoryPage({
    events,
    projection: createProjection(),
    limit: 10,
    maxBytes: 5 * 1024,
    headSeq: 2,
    nextCursor: 'seq:1',
    hasMore: true,
    projectionWindows: true,
  })
  assert.deepEqual(page.messages.map(message => message.message_id), ['newest'])
  assert.deepEqual(parseProjectedCursor(page.next_cursor), { head: 2, before: 2, emitted: 0 })
  // Forward reads never apply the reverse byte budget.
  const forward = buildHistoryPage({
    events,
    limit: 10,
    maxBytes: 5 * 1024,
    headSeq: 2,
    nextCursor: undefined,
    hasMore: false,
    projectionWindows: true,
    reverse: false,
  })
  assert.equal(forward.messages.length, 2)
})

test('build_history_page removes replayed messages using a previous cursor', () => {
  const retry = (id, seq) => event('llm/retry', { retryId: id, turn: 1, step: 1 }, seq)
  const events = [
    event('user/message', {
      id: 'u0', source: { kind: 'user' }, content: [{ type: 'text', text: 'go' }],
    }, 0),
    retry('r1', 1),
    retry('r2', 1),
    event('step/end', { turn: 1, step: 1 }, 1),
  ]
  const first = buildHistoryPage({
    events,
    projection: createProjection(),
    limit: 1,
    headSeq: 1,
    nextCursor: 'seq:1',
    hasMore: true,
    projectionWindows: true,
  })
  assert.deepEqual(first.messages.map(message => message.message_id),
    ['notice-retry-cancelled-1-r2'])
  const previous = parseProjectedCursor(first.next_cursor)
  assert.deepEqual(previous, { head: 1, before: 2, emitted: 1 })

  // The caller re-fetches the same window; replay removal drops the message
  // this cursor already emitted and advances the emitted counter.
  const second = buildHistoryPage({
    events,
    projection: createProjection(),
    limit: 1,
    headSeq: 1,
    nextCursor: 'seq:1',
    hasMore: true,
    projectionWindows: true,
    previousCursor: first.next_cursor,
  })
  assert.deepEqual(second.messages.map(message => message.message_id),
    ['notice-retry-cancelled-1-r1'])
  assert.deepEqual(parseProjectedCursor(second.next_cursor),
    { head: 1, before: 2, emitted: 2 })
  // A previous cursor whose boundary moved fails explicitly.
  assert.throws(() => buildHistoryPage({
    events: userEvents(2),
    projection: createProjection(),
    limit: 10,
    headSeq: 2,
    nextCursor: undefined,
    hasMore: false,
    projectionWindows: true,
    previousCursor: encodeProjectedCursor({ head: 1, before: 2, emitted: 0 }),
  }), HistoryCursorError)
  assert.throws(() => buildHistoryPage({
    events: [],
    projection: createProjection(),
    limit: 10,
    headSeq: 2,
    nextCursor: undefined,
    hasMore: false,
    projectionWindows: true,
    previousCursor: encodeProjectedCursor({ head: 2, before: 2, emitted: 1 }),
  }), /boundary changed/)
})

test('build_history_page enforces the message bound and native continuation', () => {
  const events = userEvents(3)
  assert.throws(() => buildHistoryPage({
    events,
    projection: createProjection(),
    limit: 2,
    headSeq: 3,
    nextCursor: 'seq:2',
    hasMore: true,
    projectionWindows: false,
  }), HistoryTooLargeError)
  assert.throws(() => buildHistoryPage({
    events,
    limit: 10,
    headSeq: 3,
    nextCursor: undefined,
    hasMore: true,
  }), /did not provide a continuation/)
  assert.throws(() => buildHistoryPage({
    events: userEvents(2),
    limit: 10,
    headSeq: 2,
    nextCursor: undefined,
    hasMore: true,
    projectionWindows: true,
  }), /did not provide a continuation/)
})

test('build_history_page rejects a reverse page that starts inside a turn', () => {
  const events = [
    event('assistant/message', {
      message: { id: 'a1', content: [{ type: 'text', text: 'partial' }] },
    }, 2),
  ]
  assert.throws(() => buildHistoryPage({
    events,
    projection: createProjection(),
    limit: 10,
    headSeq: 2,
    nextCursor: 'seq:1',
    hasMore: true,
    projectionWindows: true,
  }), HistoryTooLargeError)
  // A terminal page (no older history) may keep a mid-turn start.
  const terminal = buildHistoryPage({
    events,
    limit: 10,
    headSeq: 2,
    nextCursor: undefined,
    hasMore: false,
    projectionWindows: true,
  })
  assert.equal(terminal.messages.length, 1)
  // Trimming a reverse page requires the native cut.
  assert.throws(() => buildHistoryPage({
    events: userEvents(2),
    limit: 1,
    maxBytes: 5 * 1024,
    headSeq: undefined,
    nextCursor: 'seq:1',
    hasMore: true,
    projectionWindows: true,
  }), /history cut is missing/)
})

test('normalized message ids match the live projection', () => {
  const projection = createProjection()
  const ids = []
  for (const message of projectMessages(projection, event('user/message', {
    id: 'native', source: { kind: 'user', rpcId: 'request-1' },
    content: [{ type: 'text', text: 'hi' }],
  }, 1))) ids.push(message.message_id)
  for (const message of projectMessages(projection, event('user/message', {
    id: 'ctx', source: { kind: 'plan-mode' }, content: [],
  }, 2))) ids.push(message.message_id)
  for (const message of projectMessages(projection, event('tool/call', {
    callId: 'c1', name: 'bash', arguments: { command: 'ls' },
  }, 3))) ids.push(message.message_id)
  for (const message of projectMessages(projection, event('tool/result', {
    callId: 'c1', message: { content: [{ type: 'text', text: 'ok' }] },
  }, 4))) ids.push(message.message_id)
  for (const message of projectMessages(projection, event('llm/retry', {
    retryId: 'r1', turn: 1, step: 1,
  }, 5))) ids.push(message.message_id)
  for (const message of projectMessages(projection, event('step/end', {
    turn: 1, step: 1,
  }, 6))) ids.push(message.message_id)
  assert.deepEqual(ids, [
    'request-1', 'context-2', 'tool-call-3', 'tool-4', 'notice-5',
    'notice-retry-cancelled-6-r1',
  ])
})

test('retry cancellation survives page boundaries and matches the live projection', () => {
  const events = [
    event('user/message', {
      id: 'm1', source: { kind: 'user' }, content: [{ type: 'text', text: 'go' }],
    }, 1),
    event('llm/retry', { retryId: 'r1', turn: 1, step: 1 }, 2),
    event('llm/retry', { retryId: 'r2', turn: 1, step: 1 }, 3),
    event('step/end', { turn: 1, step: 1 }, 4),
    event('assistant/message', {
      message: { id: 'a2', content: [{ type: 'text', text: 'done' }] },
    }, 5),
  ]
  const live = aggregateTurns(events, createProjection()).map(entry => entry.message.message_id)
  assert.deepEqual(live, [
    'm1', 'notice-2', 'notice-3',
    'notice-retry-cancelled-4-r1', 'notice-retry-cancelled-4-r2', 'a2',
  ])
  // A page that starts at the settlement misses the scheduled retries unless
  // the caller seeds the projection from the older raw events.
  const projection = createProjection()
  for (const older of events.slice(1, 3)) observeEvent(projection, older)
  const paged = aggregateTurns(events.slice(3), projection)
    .map(entry => entry.message.message_id)
  assert.deepEqual(paged, live.slice(3))
})
