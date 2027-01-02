import assert from 'node:assert/strict'
import test from 'node:test'

import {
  attemptEnd,
  contentBlocks,
  contentText,
  createProjection,
  createReplyScanner,
  createWatchState,
  isRetryLifecycleEvent,
  liveFromNativeBaseline,
  liveFromNativeFrame,
  normalizeEvent,
  observeEvent,
  projectMessages,
  projectWatchFrame,
  projectWatchSnapshot,
  queueContentBlocks,
  replyEvidence,
  resetWatchState,
  turnEndCommitted,
} from '../src/projector.js'

const CTX = { watchId: 'watch-1', sessionId: 'session-1' }

function event(type, data, options = {}) {
  const record = { type, seq: options.seq ?? 1, data }
  if (options.createdAt !== undefined) record.createdAt = options.createdAt
  else if (options.time !== undefined) record.time = options.time
  return record
}

const project = (record, projection = createProjection()) => projectMessages(projection, record)

function one(record, projection = createProjection()) {
  return project(record, projection)[0]
}

function firstBlock(message) {
  return message.blocks[0]
}

function noticeOf(message) {
  const block = message.blocks.find(candidate => candidate.type === 'notice')
  assert.ok(block, 'expected a notice block')
  return block
}

const methods = output => output.map(notification => notification.method)
const notifications = (output, method) => output.filter(notification => notification.method === method)
const paramsOf = (output, method) => notifications(output, method).map(notification => notification.params)

// ---------------------------------------------------------------------------
// events.rs `mod tests` — durable projection
// ---------------------------------------------------------------------------

test('committed_history_keeps_the_source_authoring_time', () => {
  const base = () => event('assistant/message', {
    message: { id: 'message', content: [{ type: 'text', text: 'fixture' }] },
  }, { seq: 19 })
  assert.equal(one(base()).authored_at_unix_ms, 0)
  assert.equal(one({ ...base(), time: 1_725_000_000_123 }).authored_at_unix_ms, 1_725_000_000_123)
  assert.equal(one({ ...base(), createdAt: 1_725_000_000_123 }).authored_at_unix_ms,
    1_725_000_000_123)
  assert.equal(one({ ...base(), time: -5 }).authored_at_unix_ms, 0)
  // Malformed stamps are not deserializable native records.
  assert.deepEqual(project({ ...base(), time: 1.5 }), [])
  assert.deepEqual(project({ ...base(), createdAt: 'yesterday' }), [])
  assert.deepEqual(project({ ...base(), seq: 2.5 }), [])
  assert.deepEqual(project({ type: 7, seq: 1, data: {} }), [])
  assert.deepEqual(project(null), [])
  assert.equal(normalizeEvent({ type: 'turn/start' }).data, null)
})

test('user_messages_require_the_human_source', () => {
  const human = one(event('user/message', {
    id: 'm1',
    role: 'user',
    source: { kind: 'user', rpcId: 'request-1' },
    content: [{ type: 'text', text: 'hello' }],
  }))
  assert.equal(human.text, 'hello')
  assert.equal(human.message_id, 'request-1')
  assert.equal(human.delivery_id, 'request-1')
  assert.equal(human.role, 'user')
  assert.deepEqual(human.blocks, [{ type: 'text', text: 'hello' }])

  // Internal/plugin context injections are dropped silently.
  for (const kind of [
    'system-inject', 'runtime-context', 'time-context', 'skill-catalog',
    'agent-instructions', 'todo-reminder', 'tool-registry',
  ]) {
    assert.equal(one(event('user/message', {
      id: 'm2',
      source: { kind },
      content: [{ type: 'text', text: 'secret context' }],
    })), undefined, kind)
  }

  // A user/message without trustworthy authorship becomes an omission notice.
  for (const source of [{}, { kind: '' }, { kind: 7 }, null]) {
    const notice = one(event('user/message', {
      id: 'm3', source, content: [{ type: 'text', text: 'private unidentified context' }],
    }))
    assert.equal(notice.role, 'notice')
    assert.equal(notice.text, '')
    assert.equal(notice.message_id, 'context-1')
    assert.match(JSON.stringify(notice.blocks), /omission/)
    assert.match(JSON.stringify(notice.blocks), /Source context is unavailable/)
  }

  // Missing id/content or an empty body cannot become a human message.
  assert.equal(one(event('user/message', {
    source: { kind: 'user' }, content: [{ type: 'text', text: 'hello' }],
  })), undefined)
  assert.equal(one(event('user/message', {
    id: 'm4', source: { kind: 'user' },
  })), undefined)
  // A whitespace-only text block is still a block, so the message is kept.
  const blankText = one(event('user/message', {
    id: 'm4', source: { kind: 'user' }, content: [{ type: 'text', text: '   ' }],
  }))
  assert.equal(blankText.text, '   ')
  assert.deepEqual(blankText.blocks, [{ type: 'text', text: '   ' }])
  // A non-array content is empty, but non-empty blocks keep the message.
  assert.equal(one(event('user/message', {
    id: 'm5', source: { kind: 'user' }, content: 'not-an-array',
  })), undefined)
  const attachmentOnly = one(event('user/message', {
    id: 'm6',
    source: { kind: 'user' },
    content: [{ type: 'image', attachment: { attachmentId: 'sha256:x', mediaType: 'image/png' } }],
  }))
  assert.equal(attachmentOnly.blocks[0].type, 'attachment')
  // Without an rpcId the native id is the message identity.
  const nativeOnly = one(event('user/message', {
    id: 'native-id', source: { kind: 'user' }, content: [{ type: 'text', text: 'x' }],
  }))
  assert.equal(nativeOnly.message_id, 'native-id')
  assert.equal(nativeOnly.delivery_id, undefined)
  // An empty rpcId never becomes the identity.
  const emptyRpc = one(event('user/message', {
    id: 'native-id', source: { kind: 'user', rpcId: '' },
    content: [{ type: 'text', text: 'x' }],
  }))
  assert.equal(emptyRpc.message_id, 'native-id')
  assert.equal(emptyRpc.delivery_id, undefined)
})

test('question_tool_call_extracts_display_prompts_only_for_question_tools', () => {
  const blocks = contentBlocks([
    {
      type: 'tool-call',
      id: 'call-q',
      name: 'ask_user_question',
      arguments: '{"questions":[{"id":"q1","header":"Color","question":"Pick a color",'
        + '"options":[{"label":"Red"},{"label":"Blue"}],"multiSelect":false}]}',
    },
    {
      type: 'tool-call',
      id: 'call-bash',
      name: 'bash',
      arguments: { command: 'echo secret', questions: [{ id: 'x', question: 'ignored' }] },
    },
    {
      type: 'tool-call',
      id: 'call-search',
      name: 'search_question_bank',
      arguments: { questions: [{ id: 'x', question: 'also ignored', options: [{ label: 'A' }] }] },
    },
  ])
  assert.equal(blocks.length, 3)
  const question = blocks[0].questions[0]
  assert.equal(question.id, 'q1')
  assert.equal(question.question, 'Pick a color')
  assert.equal(question.header, 'Color')
  assert.deepEqual(question.options, ['Red', 'Blue'])
  assert.equal(question.multi_select, false)
  assert.equal(blocks[1].questions, undefined)
  assert.equal(blocks[2].questions, undefined)
})

test('question_tool_prompts_are_display_safe_and_bounded', () => {
  const oversized = `Pick\u001b[31m a color ${'x'.repeat(8 * 1024)}`
  const blocks = contentBlocks([{
    type: 'tool-call',
    id: 'call-q',
    name: 'ask_user_question',
    arguments: JSON.stringify({
      questions: [
        {
          id: 'q1',
          header: 'Choice\u007f',
          question: oversized,
          options: [{ label: 'Red\u001b[0m' }, { label: 'Blue\u0000' }],
          multi_select: true,
        },
        { id: 'bad\u001b', question: 'this prompt has an unsafe id' },
        { id: 'q2', question: 'Pick another', multi_select: true },
      ],
    }),
  }])
  const prompts = blocks[0].questions
  assert.equal(prompts.length, 2)
  const first = prompts[0]
  assert.equal(first.id, 'q1')
  assert.ok(!/[\u0000-\u001f\u007f]/.test(first.question))
  assert.ok(Buffer.byteLength(first.question) <= 4 * 1024)
  assert.ok(first.question.startsWith('Pick'))
  assert.equal(first.header, 'Choice')
  assert.deepEqual(first.options, ['Red [0m', 'Blue'])
  assert.equal(first.multi_select, true)
  assert.equal(prompts[1].id, 'q2')
  assert.equal(prompts[1].multi_select, true)
  assert.equal(prompts[1].options, undefined)
  assert.equal(prompts[1].header, undefined)
})

test('question prompt display budget is 32 KiB across prompts', () => {
  const questions = Array.from({ length: 9 }, (_, index) => ({
    id: `q${index + 1}`.slice(0, 2),
    question: 'q'.repeat(4096),
  }))
  // Ids collide after 9 entries, but only the first 32 prompts/32 KiB matter.
  questions.forEach((question, index) => { question.id = `q${index + 1}` })
  const blocks = contentBlocks([{
    type: 'tool-call',
    id: 'call-q',
    name: 'ask_user_question',
    arguments: { questions },
  }])
  const prompts = blocks[0].questions
  assert.equal(prompts.length, 8)
  assert.equal(prompts[7].question.length, 4080)
  // Multibyte text is bounded by bytes, not UTF-16 code units.
  const multibyte = contentBlocks([{
    type: 'tool-call',
    id: 'call-m',
    name: 'ask_user_question',
    arguments: { questions: [{ id: 'm1', question: '界'.repeat(3000) }] },
  }])
  const bounded = multibyte[0].questions[0].question
  assert.ok(Buffer.byteLength(bounded) <= 4 * 1024)
  assert.equal(bounded, '界'.repeat(1365))
  // A question made only of whitespace is not a display prompt.
  assert.equal(contentBlocks([{
    type: 'tool-call',
    id: 'call-w',
    name: 'ask_user_question',
    arguments: { questions: [{ id: 'w1', question: '   ' }] },
  }])[0].questions, undefined)
  // Too many prompts keep only the first 32.
  const many = contentBlocks([{
    type: 'tool-call',
    id: 'call-many',
    name: 'ask_user_question',
    arguments: {
      questions: Array.from({ length: 40 }, (_, index) => ({
        id: `id${index}`, question: `question ${index}`,
      })),
    },
  }])
  assert.equal(many[0].questions.length, 32)
})

test('ptc_question_dispatch_forwards_prompts_only_for_the_question_tool', () => {
  const arguments_ = {
    questions: [{
      id: 'q1',
      header: 'Choice',
      question: 'Pick one',
      options: [{ label: 'A' }, { label: 'B' }],
      multiSelect: true,
    }],
  }
  const start = one(event('tool/ptc-dispatch-start', {
    subCallId: 'sub-1', name: 'ask_user_question', arguments: arguments_,
  }))
  assert.equal(firstBlock(start).questions.length, 1)
  assert.equal(firstBlock(start).questions[0].question, 'Pick one')
  assert.deepEqual(firstBlock(start).questions[0].options, ['A', 'B'])
  assert.equal(firstBlock(start).questions[0].multi_select, true)

  const done = one(event('tool/ptc-dispatch', {
    subCallId: 'sub-1',
    name: 'ask_user_question',
    arguments: arguments_,
    isError: false,
    content: [{ type: 'text', text: '{"answers":[{"id":"q1","selected":["A"]}]}' }],
  }))
  assert.equal(firstBlock(done).questions.length, 1)
  assert.equal(firstBlock(done).questions[0].question, 'Pick one')

  const other = one(event('tool/ptc-dispatch-start', {
    subCallId: 'sub-2', name: 'search_question_bank', arguments: arguments_,
  }))
  assert.equal(firstBlock(other).questions, undefined)

  const direct = one(event('tool/call', {
    callId: 'call-q',
    name: 'ask_user_question',
    arguments: '{"questions":[{"id":"q1","question":"Pick one"}]}',
  }))
  assert.equal(firstBlock(direct).questions[0].question, 'Pick one')

  // Only object/JSON-string arguments are inspected; any other JSON type is
  // not a question payload.
  const numeric = contentBlocks([{
    type: 'tool-call', id: 'call-n', name: 'ask_user_question', arguments: 42,
  }])
  assert.equal(numeric[0].questions, undefined)
  const malformed = contentBlocks([{
    type: 'tool-call', id: 'call-bad', name: 'ask_user_question', arguments: '{oops',
  }])
  assert.equal(malformed[0].questions, undefined)
  const noQuestions = contentBlocks([{
    type: 'tool-call', id: 'call-none', name: 'ask_user_question', arguments: { prompt: 'x' },
  }])
  assert.equal(noQuestions[0].questions, undefined)
})

test('assistant_reasoning_and_tool_calls_are_not_text', () => {
  const assistant = one(event('assistant/message', {
    message: {
      id: 'a1',
      content: [
        { type: 'reasoning', text: 'hidden' },
        { type: 'text', text: 'visible' },
        { type: 'tool-call', id: 't', name: 'x', arguments: '{}' },
      ],
    },
  }))
  assert.equal(assistant.text, 'visible')
  assert.equal(contentText([{ type: 'text', text: 'a' }, { type: 'reasoning', text: 'b' }]), 'a')
  assert.equal(contentText('not-an-array'), '')
  assert.equal(contentText([{ type: 'text', text: 7 }]), '')
})

test('assistant_content_projects_text_reasoning_and_tool_blocks', () => {
  const blocks = contentBlocks([
    { type: 'reasoning', text: 'why' },
    { type: 'text', text: 'answer' },
    { type: 'tool-call', id: 'call-1', name: 'bash' },
    { type: 'image', attachment: { id: 'ignored' } },
    {
      type: 'file',
      attachment: {
        attachmentId: 'att-1', mediaType: 'text/plain', name: 'note.txt', bytes: 5,
      },
    },
  ])
  assert.equal(blocks.length, 5)
  assert.deepEqual(blocks[0], { type: 'reasoning', text: 'why' })
  assert.deepEqual(blocks[1], { type: 'text', text: 'answer' })
  assert.equal(blocks[2].call_id, 'call-1')
  assert.equal(blocks[2].name, 'bash')
  assert.equal(blocks[3].available, false)
  assert.equal(blocks[3].native, null)
  assert.equal(blocks[4].available, true)
  assert.deepEqual(blocks[4].native, {
    attachment_id: 'att-1', media_type: 'text/plain', bytes: 5, name: 'note.txt',
  })
})

test('queue_text_remains_complete_while_history_blocks_stay_bounded', () => {
  const text = `${'x'.repeat(128 * 1024)}界`
  const content = [{ type: 'text', text }]
  const queue = queueContentBlocks(content)
  assert.equal(queue.length, 1)
  assert.equal(queue[0].text, text)
  const history = contentBlocks(content)
  assert.equal(history[0].text, 'x'.repeat(128 * 1024))
  assert.equal(history[1].summary, 'Content truncated to the history page budget')
  const message = one(event('assistant/message', { message: { id: 'm1', content } }))
  assert.equal(message.text, text)
  assert.equal(message.blocks[0].text, 'x'.repeat(128 * 1024))
})

test('generic_files_default_to_octet_stream', () => {
  const blocks = contentBlocks([{
    type: 'file',
    attachment: { attachmentId: 'sha256:file', name: 'blob.bin', bytes: 9 },
  }])
  assert.equal(blocks[0].media_type, 'application/octet-stream')
  assert.equal(blocks[0].native.media_type, 'application/octet-stream')
})

test('native_file_names_keep_the_stored_leaf_bound', () => {
  const long = 'n'.repeat(200)
  const blocks = contentBlocks([{
    type: 'file',
    attachment: {
      attachmentId: 'sha256:long', mediaType: 'application/pdf', name: long, bytes: 9,
    },
  }])
  assert.equal(blocks[0].name, 'n'.repeat(128))
  assert.equal(blocks[0].native.name, long)
  assert.equal(blocks[0].native.bytes, 9)
})

test('tool_results_and_notices_project_to_ordered_blocks', () => {
  const result = one(event('tool/result', {
    message: {
      id: 'm',
      source: { callId: 'call-1' },
      content: [
        { type: 'text', text: 'done' },
        {
          type: 'image',
          attachment: {
            attachmentId: 'sha256:abc',
            mediaType: 'image/webp',
            bytes: 44,
            width: 1,
            height: 1,
            name: 'p.png',
          },
        },
      ],
    },
  }, { seq: 7 }))
  assert.equal(result.role, 'tool')
  assert.equal(result.message_id, 'tool-7')
  assert.equal(result.text, '')
  assert.equal(result.blocks.length, 1)
  assert.equal(result.blocks[0].type, 'tool_activity')
  assert.equal(result.blocks[0].call_id, 'call-1')
  assert.equal(result.blocks[0].outcome, 'succeeded')
  assert.equal(result.blocks[0].name, 'Tool')
  assert.equal(result.blocks[0].result.length, 2)
  assert.deepEqual(result.blocks[0].result[0], { type: 'text', text: 'done' })
  assert.equal(result.blocks[0].result[1].type, 'attachment')
  assert.equal(result.blocks[0].result[1].name, 'p.png')
  assert.equal(result.blocks[0].result[1].size, 44)
  assert.deepEqual(result.blocks[0].result[1].native, {
    attachment_id: 'sha256:abc',
    media_type: 'image/webp',
    width: 1,
    height: 1,
    bytes: 44,
    name: 'p.png',
  })
  const notice = one(event('llm/retry', { retryId: 'r', retry: 1, maxRetries: 3 }, { seq: 8 }))
  assert.equal(notice.role, 'notice')
  assert.equal(notice.message_id, 'notice-8')
  assert.equal(notice.text, 'Model request retry scheduled')
  assert.equal(notice.blocks[0].category, 'retry')
  assert.equal(notice.blocks[0].state, 'scheduled')
})

test('repeated_images_in_tool_results_stay_folded_under_their_tool_rows', () => {
  const attachment = {
    type: 'image',
    attachment: {
      attachmentId: 'sha256:93de4ad5',
      mediaType: 'image/jpeg',
      bytes: 103_803,
      width: 786,
      height: 1704,
      name: 'attention-capsule__iphone_light.png',
    },
  }
  for (let seq = 0; seq < 3; seq += 1) {
    const result = one(event('tool/result', {
      message: {
        id: `m${seq}`,
        source: { callId: `call-${seq}` },
        content: [{ type: 'text', text: 'read_image' }, attachment],
      },
    }, { seq }))
    assert.equal(result.blocks.length, 1)
    assert.equal(result.blocks[0].type, 'tool_activity')
    assert.equal(result.blocks[0].result[1].type, 'attachment')
    assert.equal(result.blocks[0].result[1].name, 'attention-capsule__iphone_light.png')
    assert.equal(result.blocks[0].result[1].size, 103_803)
  }
})

// ---------------------------------------------------------------------------
// events.rs `mod live_tests` — frames and baselines
// ---------------------------------------------------------------------------

test('native_frames_keep_reasoning_and_text_blocks_separate', () => {
  assert.deepEqual(liveFromNativeFrame({
    type: 'chunk', attemptId: 'a1', revision: 2, index: 0,
    chunk: { type: 'reasoning-delta', index: 0, text: 'think' },
  }), {
    attempt: 'a1',
    update: { kind: 'delta', block_id: 'reasoning-0', kind: 'reasoning', text: 'think' },
  })
  assert.deepEqual(liveFromNativeFrame({
    type: 'chunk', attemptId: 'a1', revision: 3, index: 1,
    chunk: { type: 'text-delta', index: 1, text: 'answer' },
  }), {
    attempt: 'a1',
    update: { kind: 'delta', block_id: 'text-1', kind: 'text', text: 'answer' },
  })
  assert.deepEqual(liveFromNativeFrame({
    type: 'chunk', attemptId: 'a1', revision: 4, index: 0,
    chunk: { type: 'block-end', index: 0, block: { type: 'reasoning', text: 'full' } },
  }), {
    attempt: 'a1',
    update: { replace: true, block_id: 'reasoning-0', kind: 'reasoning', text: 'full' },
  })
  // Terminal frames are classified by attempt_end, not as preview frames.
  assert.equal(liveFromNativeFrame({
    type: 'end', attemptId: 'a1', revision: 5,
    outcome: { kind: 'committed', eventType: 'assistant/message', seq: 9 },
  }), null)
  // The pure helper accepts an empty attempt id; the watch filters it.
  assert.equal(liveFromNativeFrame({ type: 'start', attemptId: '' }).attempt, '')
  assert.deepEqual(liveFromNativeFrame({ type: 'start', attemptId: 'a1' }).update,
    { kind: 'started', turn: 0, step: 0 })
  // Chunk index falls back to the frame index; untyped chunks are rejected.
  assert.equal(liveFromNativeFrame({
    type: 'chunk', attemptId: 'a1', index: 3, chunk: { type: 'text-delta', text: 'y' },
  }).update.block_id, 'text-3')
  assert.equal(liveFromNativeFrame({ type: 'chunk', attemptId: 'a1' }), null)
  assert.equal(liveFromNativeFrame({ type: 'chunk', attemptId: 'a1', chunk: {} }), null)
  assert.equal(liveFromNativeFrame({
    type: 'chunk', attemptId: 'a1', chunk: { type: 'text-delta' },
  }), null)
  assert.equal(liveFromNativeFrame({
    type: 'chunk',
    attemptId: 'a1',
    chunk: { type: 'block-end', index: 0, block: { type: 'text' } },
  }), null)
  assert.equal(liveFromNativeFrame({
    type: 'chunk',
    attemptId: 'a1',
    chunk: { type: 'block-end', index: 0, block: { type: 'tool-call' } },
  }), null)
  assert.equal(liveFromNativeFrame({
    type: 'chunk', attemptId: 'a1', chunk: { type: 'block-start' },
  }), null)
  assert.equal(liveFromNativeFrame({ type: 'mystery', attemptId: 'a1' }), null)
  assert.equal(liveFromNativeFrame({ chunk: { type: 'text-delta' } }), null)
  // u64 turn/step values truncate through u32 exactly like Rust's `as u32`.
  assert.deepEqual(liveFromNativeFrame({
    type: 'start', attemptId: 'a1', turn: 2 ** 32 + 2, step: 3,
  }).update, { kind: 'started', turn: 2, step: 3 })
})

test('turn_end_reason_is_the_authoritative_turn_outcome', () => {
  for (const [reason, expected] of [
    [{ kind: 'completed' }, true],
    [{ kind: 'max-tokens' }, true],
    [{ kind: 'error', error: { message: 'provider down' } }, false],
    [{ kind: 'aborted', reason: { kind: 'user' } }, false],
    [{ kind: 'interrupted' }, false],
    [{ kind: 'blocked' }, false],
    [{ kind: 'forked' }, false],
    [{ kind: 'plugin-extended' }, false],
    [null, false],
    ['completed', false],
    [undefined, false],
  ]) {
    assert.equal(turnEndCommitted({ turn: 1, reason }), expected, JSON.stringify(reason))
  }
  assert.equal(turnEndCommitted({ turn: 1 }), false)
  assert.equal(turnEndCommitted(null), false)
})

test('attempt_end_frames_classify_settlement_not_turn_completion', () => {
  const end = outcome => ({ type: 'end', attemptId: 'a1', revision: 5, index: 2, outcome })
  assert.deepEqual(attemptEnd(end({
    kind: 'committed', eventType: 'assistant/message', seq: 9,
  })), { kind: 'message', seq: 9 })
  assert.deepEqual(attemptEnd(end({ kind: 'committed', eventType: 'assistant/message' })),
    { kind: 'message', seq: undefined })
  assert.deepEqual(attemptEnd(end({ kind: 'committed', eventType: 'assistant/attempt', seq: 9 })),
    { kind: 'attempt' })
  assert.deepEqual(attemptEnd(end({ kind: 'abandoned' })), { kind: 'abandoned' })
  assert.deepEqual(attemptEnd(end({ kind: 'committed', eventType: 'unknown', seq: 9 })),
    { kind: 'unknown' })
  assert.deepEqual(attemptEnd(end({ kind: 'mystery' })), { kind: 'unknown' })
  assert.deepEqual(attemptEnd(end(undefined)), { kind: 'unknown' })
  assert.equal(attemptEnd({ type: 'chunk', attemptId: 'a1' }), null)
  assert.equal(attemptEnd({ type: 'end', attemptId: '', outcome: { kind: 'abandoned' } }), null)
  assert.equal(attemptEnd({ type: 'end', outcome: { kind: 'abandoned' } }), null)
})

test('assistant_baseline_replays_accumulated_text_reasoning_and_completed_blocks', () => {
  const baseline = {
    revision: 9,
    activeAttempt: {
      attemptId: 'a1',
      startedAfterSeq: 1,
      turn: 2,
      step: 3,
      nextIndex: 6,
      stream: [
        { type: 'reasoning-chunks', time0: 1, index: 0, dt: [1, 1], texts: ['think ', 'more'] },
        {
          type: 'tool-call-chunks',
          time0: 3,
          index: 1,
          dt: [],
          id: 'call',
          name: 'read',
          args: ['{', '}'],
        },
        { type: 'chunk', time: 4, chunk: { type: 'text-delta', index: 2, text: 'ans' } },
        {
          type: 'chunk',
          time: 5,
          chunk: { type: 'block-end', index: 2, block: { type: 'text', text: 'answer' } },
        },
        { type: 'chunk', time: 6, chunk: { type: 'text-delta', index: 3, text: 'beyond' } },
      ],
    },
  }
  const replay = liveFromNativeBaseline(baseline)
  assert.equal(replay.attempt, 'a1')
  assert.equal(replay.revision, 9)
  assert.deepEqual(replay.updates, [
    { kind: 'started', turn: 2, step: 3 },
    { kind: 'delta', block_id: 'reasoning-0', kind: 'reasoning', text: 'think ' },
    { kind: 'delta', block_id: 'reasoning-0', kind: 'reasoning', text: 'more' },
    { kind: 'delta', block_id: 'text-2', kind: 'text', text: 'ans' },
    { replace: true, block_id: 'text-2', kind: 'text', text: 'answer' },
  ])
})

test('assistant_baseline_requires_an_attempt_and_honors_its_chunk_bound', () => {
  assert.equal(liveFromNativeBaseline({ revision: 3 }), null)
  assert.equal(liveFromNativeBaseline({ revision: 3, activeAttempt: { attemptId: '', turn: 1 } }),
    null)
  assert.equal(liveFromNativeBaseline({ revision: 3, activeAttempt: {} }), null)

  const bounded = liveFromNativeBaseline({
    revision: 2,
    activeAttempt: {
      attemptId: 'a2',
      nextIndex: 1,
      stream: [
        { type: 'text-chunks', time0: 1, index: 0, dt: [1], texts: ['first', 'second'] },
        { type: 'mystery' },
        { type: 'text-chunks', index: 0 },
      ],
    },
  })
  assert.equal(bounded.revision, 2)
  assert.deepEqual(bounded.updates, [
    { kind: 'started', turn: 0, step: 0 },
    { kind: 'delta', block_id: 'text-0', kind: 'text', text: 'first' },
  ])

  const unknownRecords = liveFromNativeBaseline({
    activeAttempt: {
      attemptId: 'a3',
      stream: [
        { type: 'tool-call-chunks', index: 0 },
        { type: 'chunk', chunk: { type: 'block-start', index: 0, blockType: 'text' } },
        { type: 'reasoning-chunks', index: 1, dt: [], texts: ['why', 7] },
        { type: 'chunk', chunk: { type: 'text-delta', index: 2, text: 'ok' } },
        { type: 'mystery' },
      ],
    },
  })
  assert.equal(unknownRecords.revision, 0)
  assert.deepEqual(unknownRecords.updates, [
    { kind: 'started', turn: 0, step: 0 },
    { kind: 'delta', block_id: 'reasoning-1', kind: 'reasoning', text: 'why' },
    { kind: 'delta', block_id: 'text-2', kind: 'text', text: 'ok' },
  ])

  const noStream = liveFromNativeBaseline({
    revision: 7, activeAttempt: { attemptId: 'a4', turn: 2, step: 3 },
  })
  assert.equal(noStream.revision, 7)
  assert.deepEqual(noStream.updates, [{ kind: 'started', turn: 2, step: 3 }])
  // A nextIndex bound is checked before each chunk record, and tool chunks
  // advance the replayed count even though they emit nothing.
  const toolBound = liveFromNativeBaseline({
    activeAttempt: {
      attemptId: 'a5',
      nextIndex: 2,
      stream: [
        { type: 'tool-call-chunks', args: ['{}', '{}'] },
        { type: 'chunk', chunk: { type: 'text-delta', index: 0, text: 'after' } },
      ],
    },
  })
  assert.deepEqual(toolBound.updates, [{ kind: 'started', turn: 0, step: 0 }])
})

// ---------------------------------------------------------------------------
// events.rs `mod projection_tests` — real DSH shapes
// ---------------------------------------------------------------------------

test('command_and_max_output_events_project_to_notices', () => {
  const started = one(event('command/run', { commandId: 'c', name: 'build' }))
  assert.equal(firstBlock(started).category, 'command')
  assert.equal(firstBlock(started).state, 'started')
  assert.equal(firstBlock(started).summary, 'Command build started')
  assert.equal(one(event('command/run', {})).blocks[0].summary, 'Command started')
  const failed = one(event('command/done', { commandId: 'c', name: 'build', kind: 'error' }))
  assert.equal(firstBlock(failed).state, 'failed')
  assert.equal(firstBlock(failed).summary, 'Command build failed')
  assert.equal(one(event('command/done', {})).blocks[0].summary, 'Command completed')
  assert.equal(one(event('command/done', { name: 'build' })).blocks[0].summary,
    'Command build completed')
  const max = one(event('turn/end', { reason: { kind: 'max-tokens' } }))
  assert.equal(firstBlock(max).category, 'max_output')
  assert.equal(firstBlock(max).state, 'reached')
  assert.equal(max.text, '')
  assert.equal(one(event('turn/end', { reason: { kind: 'completed' } })), undefined)
  assert.equal(one(event('turn/end', { reason: 'max-tokens' })), undefined)
  assert.equal(one(event('turn/end', {})), undefined)
})

test('ptc_subcalls_settle_as_structured_tool_activity', () => {
  const start = one(event('tool/ptc-dispatch-start', { subCallId: 'sub-1', name: 'search' }))
  assert.equal(start.message_id, 'tool-ptc-1')
  assert.equal(start.blocks[0].call_id, 'sub-1')
  assert.deepEqual(start.blocks[0].stages, ['execution'])
  assert.equal(start.blocks[0].outcome, 'unspecified')
  assert.equal(start.text, '')
  const done = one(event('tool/ptc-dispatch', {
    subCallId: 'sub-1',
    name: 'search',
    isError: false,
    content: [{ type: 'text', text: 'found' }],
  }))
  assert.equal(done.blocks[0].outcome, 'succeeded')
  assert.equal(done.blocks[0].summary, undefined)
  assert.deepEqual(done.blocks[0].result, [{ type: 'text', text: 'found' }])
  // Settlement attachments live in the result parts, and failure is exposed.
  const failed = one(event('tool/ptc-dispatch', {
    subCallId: 'sub-2',
    isError: true,
    content: [
      { type: 'text', text: 'boom' },
      { type: 'image', attachment: { attachmentId: 'sha256:i', mediaType: 'image/png' } },
    ],
  }))
  assert.equal(failed.blocks[0].outcome, 'failed')
  assert.equal(failed.blocks[0].failure_code, 'tool_error')
  assert.equal(failed.blocks[0].name, 'Tool')
  assert.equal(failed.blocks[0].result.length, 2)
  assert.equal(failed.blocks[0].result[1].type, 'attachment')
  // Start events never carry a result but still expose an isError failure code.
  const failedStart = one(event('tool/ptc-dispatch-start', { subCallId: 's', isError: true }))
  assert.equal(failedStart.blocks[0].outcome, 'unspecified')
  assert.equal(failedStart.blocks[0].failure_code, 'tool_error')
  // A missing or empty sub-call id projects nothing; content is settlement-only.
  assert.equal(one(event('tool/ptc-dispatch', { name: 'search' })), undefined)
  assert.equal(one(event('tool/ptc-dispatch', { subCallId: '' })), undefined)
  const noContent = one(event('tool/ptc-dispatch', { subCallId: 'sub-3' }))
  assert.equal(noContent.blocks[0].result, undefined)
})

test('dsh_tool_calls_emit_argument_summaries_and_settlements_omit_placeholders', () => {
  const call = one(event('tool/call', {
    callId: 'c1', name: 'bash', arguments: { command: 'cargo test' },
  }))
  assert.equal(call.message_id, 'tool-call-1')
  assert.equal(call.blocks[0].summary, 'cargo test')
  assert.deepEqual(call.blocks[0].stages, ['preparation'])
  assert.equal(call.blocks[0].outcome, 'unspecified')
  const ptcStart = one(event('tool/ptc-dispatch-start', {
    subCallId: 's1', name: 'read', arguments: { file_path: 'src/main.rs' },
  }))
  assert.equal(ptcStart.blocks[0].summary, 'src/main.rs')
  const result = one(event('tool/result', {
    callId: 'c1',
    message: { content: [{ type: 'text', text: 'ok' }] },
  }))
  assert.equal(result.blocks[0].summary, undefined)
  const historyBlocks = contentBlocks([
    { type: 'tool-call', id: 'h1', name: 'grep', input: { pattern: 'TODO' } },
  ])
  assert.equal(historyBlocks[0].summary, 'TODO')
  // `arguments: null` is present, so it never falls back to `input`.
  const nullArguments = contentBlocks([
    { type: 'tool-call', id: 'h2', name: 'grep', arguments: null, input: { pattern: 'TODO' } },
  ])
  assert.equal(nullArguments[0].summary, undefined)
})

test('null_interrupted_is_absence_for_empty_assistant_messages', () => {
  const empty = one(event('assistant/message', {
    interrupted: null, message: { id: 'a1', content: [] },
  }))
  assert.equal(empty, undefined)
  const interrupted = one(event('assistant/message', {
    interrupted: true, message: { id: 'a2', content: [] },
  }))
  assert.ok(interrupted)
  assert.equal(interrupted.text, '')
  assert.equal(interrupted.blocks, undefined)
  // Native quirk: any non-null `interrupted` value is an interrupt marker.
  const falseMarker = one(event('assistant/message', {
    interrupted: false, message: { id: 'a3', content: [] },
  }))
  assert.ok(falseMarker)
  assert.equal(falseMarker.blocks, undefined)
  assert.equal(one(event('assistant/message', { message: { id: 'a4', content: [] } })), undefined)
  assert.equal(one(event('assistant/message', {
    message: { content: [{ type: 'text', text: 'no id' }] },
  })), undefined)
  assert.equal(one(event('assistant/message', { message: { id: 'a5' } })), undefined)
  assert.equal(one(event('assistant/message', {})), undefined)
})

test('an_explicit_json_null_error_is_absence_not_a_failed_outcome', () => {
  const result = one(event('tool/result', {
    callId: 'c1',
    error: null,
    message: { isError: false, content: [{ type: 'text', text: 'ok' }] },
  }))
  assert.equal(result.blocks[0].outcome, 'succeeded')
  assert.equal(result.blocks[0].failure_code, undefined)
  // A real native error member is a failure even without isError.
  const errored = one(event('tool/result', {
    callId: 'c1', error: { message: 'down' }, message: { content: [] },
  }))
  assert.equal(errored.blocks[0].outcome, 'failed')
  assert.equal(errored.blocks[0].failure_code, 'tool_error')
  const end = one(event('compaction/end', { error: null }))
  assert.equal(end.blocks[0].state, 'completed')
  const failed = one(event('compaction/end', { error: { message: 'x' } }))
  assert.equal(failed.blocks[0].state, 'failed')
  assert.equal(firstBlock(one(event('compaction/start', {}))).state, 'started')
})

test('a_bounded_tool_result_is_marked_as_truncated', () => {
  const output = 'x'.repeat(5000)
  const result = one(event('tool/result', {
    callId: 'c1', message: { content: [{ type: 'text', text: output }] },
  }))
  assert.equal(result.blocks[0].result[0].text.length, 4 * 1024)
  assert.equal(noticeOf(result).summary, 'Tool output truncated to the history page budget')
  assert.equal(noticeOf(result).category, 'unsupported_content')
})

test('a_bounded_ptc_settlement_is_marked_as_truncated', () => {
  const output = 'y'.repeat(5000)
  const settled = one(event('tool/ptc-dispatch', {
    subCallId: 'sub-1', name: 'search', isError: false,
    content: [{ type: 'text', text: output }],
  }))
  assert.equal(settled.blocks[0].result[0].text.length, 4 * 1024)
  assert.equal(noticeOf(settled).summary, 'Tool output truncated to the history page budget')
})

test('a_scheduled_retry_is_cancelled_when_its_step_ends', () => {
  const projection = createProjection()
  const scheduled = project(event('llm/retry', {
    retryId: 'r1', turn: 2, step: 3, retry: 1, maxRetries: 3,
  }), projection)
  assert.equal(firstBlock(scheduled[0]).state, 'scheduled')
  const ended = project(event('step/end', { turn: 2, step: 3 }), projection)
  assert.equal(ended.length, 1)
  assert.equal(firstBlock(ended[0]).state, 'cancelled')
  assert.equal(ended[0].message_id, 'notice-retry-cancelled-1-r1')
  assert.equal(ended[0].text, '')
  // A different step or turn does not cancel the retry.
  const projection2 = createProjection()
  project(event('llm/retry', { retryId: 'r2', turn: 2, step: 3 }), projection2)
  assert.deepEqual(project(event('step/end', { turn: 2, step: 4 }), projection2), [])
  assert.equal(projection2.retries.size, 1)
  // Settlement without turn/step cancels a retry without turn/step.
  const projection3 = createProjection()
  project(event('llm/retry', { retryId: 'r3' }), projection3)
  assert.equal(project(event('turn/end', {}), projection3).length, 1)
})

test('two_cancelled_retries_get_distinct_notice_ids', () => {
  const projection = createProjection()
  project(event('llm/retry', { retryId: 'r1', turn: 2, step: 3 }, { seq: 1 }), projection)
  project(event('llm/retry', { retryId: 'r2', turn: 2, step: 3 }, { seq: 2 }), projection)
  const ended = project(event('step/end', { turn: 2, step: 3 }, { seq: 3 }), projection)
  const cancelled = ended.filter(message => message.blocks[0].state === 'cancelled')
  assert.equal(cancelled.length, 2)
  assert.deepEqual(cancelled.map(message => message.message_id), [
    'notice-retry-cancelled-3-r1', 'notice-retry-cancelled-3-r2',
  ])
  assert.equal(new Set(cancelled.map(message => message.message_id)).size, 2)
})

test('a_started_retry_is_not_cancelled_by_step_end', () => {
  const projection = createProjection()
  project(event('llm/retry', { retryId: 'r1', turn: 2, step: 3 }), projection)
  project(event('llm/retry-started', { retryId: 'r1', turn: 2, step: 3 }), projection)
  assert.equal(projection.retries.size, 0)
  const ended = project(event('step/end', { turn: 2, step: 3 }), projection)
  assert.equal(ended.length, 0)
  // A non-string retry id still projects the scheduled notice but never
  // enters the pending-retry map.
  const nonString = project(event('llm/retry', { retryId: 7 }), projection)
  assert.equal(nonString.length, 1)
  assert.equal(nonString[0].blocks[0].state, 'scheduled')
  const startedNotice = project(event('llm/retry-started', {}), projection)
  assert.equal(startedNotice[0].blocks[0].state, 'started')
  observeEvent(projection, event('step/end', {}))
  assert.deepEqual(projectMessages(projection, null), [])
})

test('cancelled retries sort by code point order', () => {
  const projection = createProjection()
  for (const [index, retryId] of ['r1', 'r2', 'r10', 'r'].entries()) {
    project(event('llm/retry', { retryId, turn: 4, step: 1 }, { seq: index + 1 }), projection)
  }
  const ended = project(event('step/end', { turn: 4, step: 1 }, { seq: 9 }), projection)
  assert.deepEqual(ended.map(message => message.message_id), [
    'notice-retry-cancelled-9-r', 'notice-retry-cancelled-9-r1',
    'notice-retry-cancelled-9-r10', 'notice-retry-cancelled-9-r2',
  ])
})

test('max output notice is ordered before cancelled retries on turn end', () => {
  const projection = createProjection()
  project(event('llm/retry', { retryId: 'r2', turn: 4, step: 1 }, { seq: 1 }), projection)
  project(event('llm/retry', { retryId: 'r1', turn: 4, step: 1 }, { seq: 2 }), projection)
  const ended = project(event('turn/end', { turn: 4, reason: { kind: 'max-tokens' } }, { seq: 3 }),
    projection)
  assert.deepEqual(ended.map(message => message.message_id), [
    'notice-3', 'notice-retry-cancelled-3-r1', 'notice-retry-cancelled-3-r2',
  ])
  assert.equal(ended[0].blocks[0].category, 'max_output')
  assert.deepEqual(ended.slice(1).map(message => message.blocks[0].state), ['cancelled', 'cancelled'])
})

test('user_images_are_history_attachments_not_body_text', () => {
  const message = one(event('user/message', {
    id: 'u1',
    source: { kind: 'user' },
    content: [
      { type: 'text', text: 'look' },
      {
        type: 'image',
        attachment: {
          attachmentId: 'sha256:x',
          mediaType: 'image/png',
          bytes: 3,
          width: 1,
          height: 1,
          name: 'a.png',
        },
      },
    ],
  }))
  assert.equal(message.text, 'look')
  assert.equal(message.blocks[1].type, 'attachment')
  assert.deepEqual(message.blocks[1].native, {
    attachment_id: 'sha256:x',
    media_type: 'image/png',
    width: 1,
    height: 1,
    bytes: 3,
    name: 'a.png',
  })
})

test('context_sources_keep_specific_labels', () => {
  for (const [kind, label] of [
    ['agent-message', 'Agent context updated'],
    ['subagent-settled', 'Subagent context updated'],
    ['plan-mode', 'Plan mode context updated'],
    ['schedule', 'Schedule context updated'],
    ['compact-checkpoint', 'Compaction checkpoint updated'],
    ['team-message', 'Team context updated'],
    ['goal', 'Goal context updated'],
    ['session-reference', 'Session reference context updated'],
    ['webhook', 'Webhook context updated'],
  ]) {
    const message = one(event('user/message', {
      id: 'ctx-1', source: { kind }, content: [{ type: 'text', text: 'private plan body' }],
    }))
    assert.equal(message.role, 'notice')
    assert.equal(message.blocks[0].category, 'context')
    assert.equal(message.blocks[0].summary, label)
    assert.ok(!message.text.includes('private'))
  }
})

test('unknown_content_blocks_and_truncation_are_visible', () => {
  const huge = 'x'.repeat(140 * 1024)
  const message = one(event('assistant/message', {
    message: {
      id: 'm1',
      content: [
        { type: 'text', text: huge },
        { type: 'future_block', payload: 'opaque' },
      ],
    },
  }))
  assert.equal(message.blocks[0].text.length, 128 * 1024)
  assert.ok(message.blocks.some(block => block.summary
    === 'Unsupported content block: future_block'))
  assert.ok(message.blocks.some(block => block.summary
    === 'Content truncated to the history page budget'))
  // Blocks without a type tag are reported as unknown.
  assert.equal(contentBlocks([{ payload: 1 }])[0].summary, 'Unsupported content block: unknown')
  // A tool call without an id is dropped, not surfaced as an unknown block.
  assert.deepEqual(contentBlocks([{ type: 'tool-call', name: 'bash' }]), [])
  // A bare image block is a metadata-only attachment, never body text.
  const bareImage = contentBlocks([{ type: 'image' }])
  assert.equal(bareImage[0].type, 'attachment')
  assert.equal(bareImage[0].available, false)
})

test('attachments_without_identity_stay_visible_but_unavailable', () => {
  const message = one(event('assistant/message', {
    message: {
      id: 'm2',
      content: [
        { type: 'text', text: 'look' },
        {
          type: 'image',
          attachment: { mediaType: 'image/png', name: '../secret.png', bytes: 9 },
        },
      ],
    },
  }))
  assert.equal(message.blocks[1].available, false)
  assert.equal(message.blocks[1].native, null)
  assert.equal(message.blocks[1].name, '')
  assert.equal(message.blocks[1].size, 9)
  // An explicit null nested descriptor is metadata-only, not a crash.
  const bare = contentBlocks([{ type: 'image', attachment: null }])
  assert.equal(bare[0].available, false)
  assert.equal(bare[0].media_type, '')
  assert.equal(bare[0].name, '')
  assert.equal(bare[0].size, 0)
})

test('assistant_message_without_text_preserves_non_text_blocks', () => {
  const reasoningOnly = one(event('assistant/message', {
    message: { id: 'm-reason', content: [{ type: 'reasoning', text: 'checking state' }] },
  }))
  assert.deepEqual(reasoningOnly.blocks, [{ type: 'reasoning', text: 'checking state' }])
  const toolOnly = one(event('assistant/message', {
    message: {
      id: 'm-tool',
      content: [{ type: 'tool-call', id: 'call-1', name: 'read_file', arguments: '{}' }],
    },
  }))
  assert.equal(toolOnly.blocks[0].call_id, 'call-1')
  assert.equal(toolOnly.blocks[0].name, 'read_file')
  const attachmentOnly = one(event('assistant/message', {
    message: {
      id: 'm-img',
      content: [{ type: 'image', attachment: { mediaType: 'image/png', bytes: 12 } }],
    },
  }))
  assert.equal(attachmentOnly.blocks[0].type, 'attachment')
  assert.equal(attachmentOnly.blocks[0].available, false)
})

// ---------------------------------------------------------------------------
// Additional durable-event boundaries
// ---------------------------------------------------------------------------

test('tool_result_call_id_resolution_is_presence_based', () => {
  const viaSource = one(event('tool/result', { message: { source: { callId: 'from-source' } } }))
  assert.equal(viaSource.blocks[0].call_id, 'from-source')
  const viaData = one(event('tool/result', { callId: 'from-data' }))
  assert.equal(viaData.blocks[0].call_id, 'from-data')
  const viaSnake = one(event('tool/result', { call_id: 'from-snake' }))
  assert.equal(viaSnake.blocks[0].call_id, 'from-snake')
  // The first present member wins even when it is not a string.
  assert.equal(one(event('tool/result', {
    callId: 'fallback', message: { source: { callId: 7 } },
  })), undefined)
  assert.equal(one(event('tool/result', { message: {} })), undefined)
  // An empty native call id is still a call identity.
  const empty = one(event('tool/result', { callId: '' }))
  assert.equal(empty.blocks[0].call_id, '')
  // isError without a message content keeps the settlement activity.
  const isError = one(event('tool/result', { callId: 'c', message: { isError: true } }))
  assert.equal(isError.blocks[0].outcome, 'failed')
  assert.equal(isError.blocks[0].result, undefined)
})

test('tool_call_requires_a_call_id_and_accepts_argument_fallbacks', () => {
  assert.equal(one(event('tool/call', { name: 'bash' })), undefined)
  const empty = one(event('tool/call', { callId: '', name: 'bash' }))
  assert.equal(empty.blocks[0].call_id, '')
  assert.equal(empty.blocks[0].name, 'bash')
  assert.equal(one(event('tool/call', { callId: 'c' })).blocks[0].name, 'Tool')
  assert.equal(one(event('tool/call', {
    callId: 'c', name: 'read', input: { file_path: '/x' },
  })).blocks[0].summary, '/x')
  // `arguments` is present but not a summary category value → no summary.
  assert.equal(one(event('tool/call', { callId: 'c', name: 'bash', arguments: 7 }))
    .blocks[0].summary, undefined)
})

test('attachment sanitization is byte/character exact', () => {
  const blocks = contentBlocks([{
    type: 'image',
    attachment: {
      attachmentId: 'sha256:a',
      mediaType: 'image/png; charset=utf-8',
      name: 'bad/name\u0000.png',
      bytes: 1,
      width: 2 ** 32,
      height: 3,
    },
  }])
  assert.equal(blocks[0].media_type, '')
  assert.equal(blocks[0].name, '')
  assert.equal(blocks[0].available, true)
  assert.equal(blocks[0].native.media_type, '')
  assert.equal(blocks[0].native.width, undefined)
  assert.equal(blocks[0].native.height, 3)
  // Control characters are stripped from the native leaf name, and an empty
  // name produces no native name at all.
  const controlled = contentBlocks([{
    type: 'file',
    attachment: {
      attachmentId: 'sha256:b', mediaType: 'text/plain', name: 'a\u0000b\n.txt', bytes: 2,
    },
  }])
  assert.equal(controlled[0].name, 'ab.txt')
  assert.equal(controlled[0].native.name, 'ab.txt')
  const nameless = contentBlocks([{
    type: 'file',
    attachment: { attachmentId: 'sha256:c', mediaType: 'text/plain' },
  }])
  assert.equal(nameless[0].name, '')
  assert.equal(nameless[0].native.name, undefined)
  assert.equal(nameless[0].size, 0)
  // Display names count characters; stored leaf names count UTF-8 bytes.
  const multibyte = contentBlocks([{
    type: 'file',
    attachment: { attachmentId: 'sha256:d', mediaType: 'text/plain', name: '界'.repeat(100) },
  }])
  assert.equal([...multibyte[0].name].length, 100)
  assert.equal(Buffer.byteLength(multibyte[0].native.name), 255)
  // A nested descriptor overrides the wrapper type's attachment rules for
  // content *parts* (tool results), not for decoded content blocks.
  const nested = one(event('tool/result', {
    callId: 'c',
    message: { content: [{ type: 'future', attachment: { attachmentId: 'sha256:e' } }] },
  }))
  assert.equal(nested.blocks.length, 1)
  assert.equal(nested.blocks[0].result[0].type, 'attachment')
  assert.equal(nested.blocks[0].result[0].available, true)
})

test('compaction and retry lifecycle events are classified', () => {
  assert.equal(isRetryLifecycleEvent(event('llm/retry', {})), true)
  assert.equal(isRetryLifecycleEvent(event('llm/retry-started', {})), true)
  assert.equal(isRetryLifecycleEvent(event('step/end', {})), true)
  assert.equal(isRetryLifecycleEvent(event('turn/end', {})), true)
  assert.equal(isRetryLifecycleEvent(event('assistant/message', {})), false)
  assert.equal(isRetryLifecycleEvent({ seq: 1 }), false)
  assert.equal(isRetryLifecycleEvent(null), false)
  const compaction = one(event('compaction/start', {}))
  assert.equal(compaction.text, 'Compaction started')
  assert.equal(noticeOf(compaction).summary, 'Compaction started')
  assert.equal(one(event('assistant/attempt', {})), undefined)
  assert.equal(one(event('turn/start', {})), undefined)
  assert.equal(one(event('session/interrupted', {})), undefined)
})

// ---------------------------------------------------------------------------
// Watch layer (`connection.rs` `Watch::follow` / `TurnTracking`)
// ---------------------------------------------------------------------------

function snapshot(cursor, overrides = {}) {
  return { type: 'snapshot', cursor, records: [], hasMore: true, ...overrides }
}

test('snapshot establishes the history cursor before baseline live updates', () => {
  const state = createWatchState(CTX)
  const output = projectWatchSnapshot(state, snapshot(42, {
    assistantStream: {
      revision: 9,
      activeAttempt: {
        attemptId: 'a1',
        turn: 2,
        step: 3,
        stream: [{ type: 'text-chunks', index: 0, texts: ['hi'] }],
      },
    },
  }))
  assert.deepEqual(methods(output), ['history.batch', 'live.started', 'live.delta'])
  const batch = paramsOf(output, 'history.batch')[0]
  assert.deepEqual(batch, {
    watch_id: 'watch-1', session_id: 'session-1', cursor: 'seq:42', messages: [],
  })
  assert.deepEqual(paramsOf(output, 'live.started')[0], {
    watch_id: 'watch-1', session_id: 'session-1', attempt: 'a1', turn: 2, step: 3,
  })
  assert.equal(state.historyHead, 'seq:42')
  // Baseline revisions are inserted before emission: overlapping frames drop.
  assert.deepEqual(projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: { type: 'chunk', attemptId: 'a1', revision: 9, chunk: { type: 'text-delta', index: 0, text: 'stale' } },
  }), [])
  const newer = projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: { type: 'chunk', attemptId: 'a1', revision: 10, chunk: { type: 'text-delta', index: 0, text: 'x' } },
  })
  assert.deepEqual(methods(newer), ['live.delta'])
  // A completed native block is a replace, not an append: emitting it as a
  // delta would duplicate the block text in every preview accumulator.
  const reset = projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: {
      type: 'chunk', attemptId: 'a1', revision: 11,
      chunk: { type: 'block-end', index: 0, block: { type: 'text', text: 'final' } },
    },
  })
  assert.deepEqual(methods(reset), ['live.reset'])
  assert.deepEqual(paramsOf(reset, 'live.reset')[0], {
    watch_id: 'watch-1', session_id: 'session-1', attempt: 'a1',
    block_id: 'text-0', kind: 'text', text: 'final',
  })
})

test('snapshot records project durable messages and retry cancellations', () => {
  const state = createWatchState(CTX)
  const output = projectWatchSnapshot(state, snapshot(3, {
    records: [
      {
        event: event('assistant/message', {
          message: { id: 'a1', content: [{ type: 'text', text: 'hello' }] },
        }, { seq: 2 }),
      },
      { event: { seq: 2 } },
    ],
  }))
  assert.deepEqual(methods(output), ['history.batch'])
  const messages = paramsOf(output, 'history.batch')[0].messages
  assert.equal(messages.length, 1)
  assert.equal(messages[0].message_id, 'a1')
  assert.equal(messages[0].text, 'hello')
})

test('invalid snapshots and events emit a history reset', () => {
  const state = createWatchState(CTX)
  projectWatchSnapshot(state, snapshot(5))
  assert.deepEqual(projectWatchSnapshot(state, snapshot('not-a-number')), [{
    method: 'history.reset',
    params: { watch_id: 'watch-1', session_id: 'session-1', reason: 'invalid-native-watch-snapshot' },
  }])
  // Rust does not reset projection state for invalid frames: the last head stays.
  assert.equal(state.historyHead, 'seq:5')
  assert.deepEqual(projectWatchFrame(state, { type: 'event', event: { seq: 1 } }), [{
    method: 'history.reset',
    params: { watch_id: 'watch-1', session_id: 'session-1', reason: 'invalid-native-watch-event' },
  }])
  assert.deepEqual(projectWatchFrame(state, { type: 'event' }), [{
    method: 'history.reset',
    params: { watch_id: 'watch-1', session_id: 'session-1', reason: 'invalid-native-watch-event' },
  }])
})

test('turn boundaries emit run phase and the authoritative outcome', () => {
  const state = createWatchState(CTX)
  assert.deepEqual(projectWatchFrame(state, {
    type: 'event', event: event('turn/start', { turn: 1 }),
  }), [{
    method: 'run_phase',
    params: { watch_id: 'watch-1', session_id: 'session-1', running: true },
  }])
  assert.equal(state.turn.open, true)
  const boundary = projectWatchFrame(state, {
    type: 'event', event: event('turn/end', { turn: 1, reason: { kind: 'completed' } }, { seq: 9 }),
  })
  assert.deepEqual(methods(boundary), ['live.ended', 'run_phase'])
  assert.deepEqual(paramsOf(boundary, 'live.ended')[0], {
    watch_id: 'watch-1',
    session_id: 'session-1',
    attempt: 'turn:1',
    committed: true,
  })
  assert.deepEqual(paramsOf(boundary, 'run_phase')[0], {
    watch_id: 'watch-1', session_id: 'session-1', running: false,
  })
  assert.equal(state.turn.open, false)
  // A boundary without a turn number synthesizes a unique attempt identity.
  const noTurn = projectWatchFrame(state, {
    type: 'event', event: event('turn/end', {}, { seq: 11 }),
  })
  assert.equal(paramsOf(noTurn, 'live.ended')[0].attempt, 'turn-end:11')
  assert.equal(paramsOf(noTurn, 'live.ended')[0].committed, false)
  // Every non-committed reason stays failed.
  for (const reason of [
    { kind: 'error' }, { kind: 'aborted' }, { kind: 'interrupted' }, { kind: 'blocked' },
    { kind: 'forked' }, { kind: 'plugin-extended' }, null,
  ]) {
    const output = projectWatchFrame(state, {
      type: 'event', event: event('turn/end', { turn: 2, reason }),
    })
    assert.equal(paramsOf(output, 'live.ended')[0].committed, false, JSON.stringify(reason))
  }
})

test('max-tokens turn end orders notice before ended and run phase', () => {
  const state = createWatchState(CTX)
  const output = projectWatchFrame(state, {
    type: 'event', event: event('turn/end', {
      turn: 4, reason: { kind: 'max-tokens' },
    }, { seq: 7 }),
  })
  assert.deepEqual(methods(output), ['history.batch', 'live.ended', 'run_phase'])
  const messages = paramsOf(output, 'history.batch')[0].messages
  assert.equal(messages[0].message_id, 'notice-7')
  assert.equal(messages[0].blocks[0].category, 'max_output')
  assert.equal(paramsOf(output, 'live.ended')[0].committed, true)
  assert.equal(paramsOf(output, 'live.ended')[0].committed_seq, undefined)
})

test('failed and cancelled turn ends project turn notices before ended and run phase', () => {
  for (const [kind, expectedState, expectedSummary] of [
    ['error', 'failed', 'Turn failed'],
    ['blocked', 'failed', 'Turn blocked'],
    ['interrupted', 'failed', 'Turn interrupted'],
    ['aborted', 'cancelled', 'Turn cancelled'],
  ]) {
    const state = createWatchState(CTX)
    const output = projectWatchFrame(state, {
      type: 'event',
      event: event('turn/end', { turn: 4, reason: { kind } }, { seq: 9 }),
    })
    assert.deepEqual(methods(output), ['history.batch', 'live.ended', 'run_phase'], kind)
    const messages = paramsOf(output, 'history.batch')[0].messages
    assert.equal(messages[0].message_id, 'notice-9', kind)
    assert.equal(messages[0].role, 'notice', kind)
    assert.equal(messages[0].blocks[0].category, 'turn', kind)
    assert.equal(messages[0].blocks[0].state, expectedState, kind)
    assert.equal(messages[0].blocks[0].summary, expectedSummary, kind)
    assert.equal(paramsOf(output, 'live.ended')[0].committed, false, kind)
  }
  for (const kind of ['completed', 'forked', 'plugin-extended']) {
    const state = createWatchState(CTX)
    const output = projectWatchFrame(state, {
      type: 'event',
      event: event('turn/end', { turn: 4, reason: { kind } }, { seq: 10 }),
    })
    assert.deepEqual(methods(output), ['live.ended', 'run_phase'], kind)
  }
})

test('legacy session interruption is not a completed turn', () => {
  const state = createWatchState(CTX)
  projectWatchFrame(state, { type: 'event', event: event('turn/start', { turn: 3 }) })
  const output = projectWatchFrame(state, {
    type: 'event', event: event('session/interrupted', { turn: 3 }, { seq: 8 }),
  })
  assert.deepEqual(methods(output), ['live.ended', 'run_phase'])
  assert.equal(paramsOf(output, 'live.ended')[0].committed, false)
  assert.equal(paramsOf(output, 'live.ended')[0].attempt, 'turn:3')
  assert.equal(state.turn.open, false)
})

test('turn end uses the last observed attempt identity', () => {
  const state = createWatchState(CTX)
  projectWatchFrame(state, { type: 'event', event: event('turn/start', { turn: 1 }) })
  projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: { type: 'start', attemptId: 'attempt-a', revision: 1, turn: 1, step: 1 },
  })
  const output = projectWatchFrame(state, {
    type: 'event', event: event('turn/end', { turn: 1, reason: { kind: 'error' } }),
  })
  assert.equal(paramsOf(output, 'live.ended')[0].attempt, 'attempt-a')
  // After the boundary the attempt association is gone.
  const next = projectWatchFrame(state, {
    type: 'event', event: event('turn/end', { turn: 2, reason: { kind: 'error' } }),
  })
  assert.equal(paramsOf(next, 'live.ended')[0].attempt, 'turn:2')
})

test('completed assistant message keeps its attempt association and ends committed', () => {
  const state = createWatchState(CTX)
  projectWatchFrame(state, { type: 'event', event: event('turn/start', { turn: 1 }) })
  const output = projectWatchFrame(state, {
    type: 'event',
    attempt_id: 'attempt-a',
    event: event('assistant/message', {
      message: { id: 'a1', content: [{ type: 'text', text: 'answer' }] },
    }, { seq: 5 }),
  })
  assert.deepEqual(methods(output), ['history.batch'])
  const message = paramsOf(output, 'history.batch')[0].messages[0]
  assert.equal(message.origin_attempt, 'attempt-a')
  const end = projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: {
      type: 'end',
      attemptId: 'attempt-a',
      revision: 2,
      outcome: { kind: 'committed', eventType: 'assistant/message', seq: 5 },
    },
  })
  assert.deepEqual(methods(end), ['live.ended'])
  assert.equal(paramsOf(end, 'live.ended')[0].committed, true)
  assert.equal(paramsOf(end, 'live.ended')[0].committed_seq, 5)
})

test('interrupted partial message reports failure before its history batch', () => {
  const state = createWatchState(CTX)
  projectWatchFrame(state, { type: 'event', event: event('turn/start', { turn: 1 }) })
  const output = projectWatchFrame(state, {
    type: 'event',
    attempt_id: 'attempt-a',
    event: event('assistant/message', {
      interrupted: true,
      message: { id: 'a1', content: [{ type: 'text', text: 'partial' }] },
    }, { seq: 5 }),
  })
  assert.deepEqual(methods(output), ['live.ended', 'history.batch'])
  assert.deepEqual(paramsOf(output, 'live.ended')[0], {
    watch_id: 'watch-1',
    session_id: 'session-1',
    attempt: 'attempt-a',
    committed: false,
  })
  assert.equal(paramsOf(output, 'history.batch')[0].messages[0].origin_attempt, undefined)
  // The matching stream end must not claim success.
  assert.deepEqual(projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: {
      type: 'end',
      attemptId: 'attempt-a',
      revision: 2,
      outcome: { kind: 'committed', eventType: 'assistant/message', seq: 5 },
    },
  }), [])
  // The authoritative turn boundary still reports the failure.
  const boundary = projectWatchFrame(state, {
    type: 'event', event: event('turn/end', { turn: 1, reason: { kind: 'interrupted' } }),
  })
  assert.equal(paramsOf(boundary, 'live.ended')[0].committed, false)
  assert.equal(paramsOf(boundary, 'live.ended')[0].attempt, 'attempt-a')
})

test('interrupted tracking rings stay bounded to 64 entries', () => {
  const state = createWatchState(CTX)
  projectWatchFrame(state, { type: 'event', event: event('turn/start', { turn: 1 }) })
  for (let index = 0; index < 70; index += 1) {
    projectWatchFrame(state, {
      type: 'event',
      attempt_id: `attempt-${index}`,
      event: event('assistant/message', {
        interrupted: true, message: { id: `a${index}`, content: [] },
      }, { seq: index + 1 }),
    })
  }
  assert.equal(state.turn.interruptedAttempts.length, 64)
  assert.equal(state.turn.interruptedSeqs.length, 64)
  assert.equal(state.turn.interruptedAttempts.at(-1), 'attempt-69')
  assert.equal(state.turn.interruptedSeqs.at(-1), 70)
})

test('an interrupted message without an attempt id suppresses its stream end by seq', () => {
  const state = createWatchState(CTX)
  projectWatchFrame(state, { type: 'event', event: event('turn/start', { turn: 1 }) })
  projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: { type: 'start', attemptId: 'attempt-a', revision: 1 },
  })
  const output = projectWatchFrame(state, {
    type: 'event',
    event: event('assistant/message', {
      interrupted: true, message: { id: 'a1', content: [] },
    }, { seq: 6 }),
  })
  // No envelope attempt: the last observed attempt owns the failure.
  assert.equal(paramsOf(output, 'live.ended')[0].attempt, 'attempt-a')
  assert.deepEqual(projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: {
      type: 'end',
      attemptId: 'attempt-a',
      revision: 2,
      outcome: { kind: 'committed', eventType: 'assistant/message', seq: 6 },
    },
  }), [])
})

test('a delayed stream end cannot override a failed turn boundary', () => {
  const state = createWatchState(CTX)
  projectWatchFrame(state, { type: 'event', event: event('turn/start', { turn: 1 }) })
  const failed = projectWatchFrame(state, {
    type: 'event', event: event('turn/end', { turn: 1, reason: { kind: 'error' } }),
  })
  assert.equal(paramsOf(failed, 'live.ended')[0].committed, false)
  assert.deepEqual(projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: {
      type: 'end',
      attemptId: 'attempt-a',
      revision: 1,
      outcome: { kind: 'committed', eventType: 'assistant/message', seq: 5 },
    },
  }), [])
})

test('attempt settlements defer to the turn boundary', () => {
  const state = createWatchState(CTX)
  projectWatchFrame(state, { type: 'event', event: event('turn/start', { turn: 1 }) })
  // A retried failed attempt is not a turn outcome.
  assert.deepEqual(projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: {
      type: 'end',
      attemptId: 'attempt-failed',
      revision: 1,
      outcome: { kind: 'committed', eventType: 'assistant/attempt', seq: 3 },
    },
  }), [])
  assert.deepEqual(projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: {
      type: 'end',
      attemptId: 'attempt-unknown',
      revision: 1,
      outcome: { kind: 'mystery' },
    },
  }), [])
  // An abandoned settlement fails that attempt, but the turn end stays
  // authoritative.
  const abandoned = projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: {
      type: 'end',
      attemptId: 'attempt-abandoned',
      revision: 1,
      outcome: { kind: 'abandoned' },
    },
  })
  assert.deepEqual(methods(abandoned), ['live.ended'])
  assert.equal(paramsOf(abandoned, 'live.ended')[0].committed, false)
  projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: {
      type: 'end',
      attemptId: 'attempt-a',
      revision: 1,
      outcome: { kind: 'committed', eventType: 'assistant/message', seq: 9 },
    },
  })
  const boundary = projectWatchFrame(state, {
    type: 'event', event: event('turn/end', { turn: 1, reason: { kind: 'error' } }),
  })
  assert.equal(paramsOf(boundary, 'live.ended')[0].committed, false)
  assert.equal(paramsOf(boundary, 'live.ended')[0].attempt, 'attempt-a')
})

test('revision gate drops duplicate and stale frames and evicts at 64 attempts', () => {
  const state = createWatchState(CTX)
  const frame = (attemptId, revision, text) => ({
    type: 'assistant-stream',
    frame: {
      type: 'chunk', attemptId, revision, chunk: { type: 'text-delta', index: 0, text },
    },
  })
  assert.deepEqual(methods(projectWatchFrame(state, frame('a', 2, 'first'))), ['live.delta'])
  assert.deepEqual(projectWatchFrame(state, frame('a', 2, 'dupe')), [])
  assert.deepEqual(projectWatchFrame(state, frame('a', 1, 'stale')), [])
  assert.deepEqual(methods(projectWatchFrame(state, frame('a', 3, 'newer'))), ['live.delta'])
  // A frame without a revision defaults to 0 and is accepted once per attempt.
  const noRevision = attemptId => ({
    type: 'assistant-stream',
    frame: {
      type: 'chunk', attemptId, chunk: { type: 'text-delta', index: 0, text: 'x' },
    },
  })
  assert.equal(methods(projectWatchFrame(state, noRevision('b'))).length, 1)
  assert.deepEqual(projectWatchFrame(state, noRevision('b')), [])
  // Empty attempt ids never reach the revision gate or live emission.
  assert.deepEqual(projectWatchFrame(state, frame('', 9, 'nope')), [])
  // A rejected non-end frame does not consume the revision (Rust order).
  const rejected = {
    type: 'assistant-stream',
    frame: { type: 'chunk', attemptId: 'c', revision: 4, chunk: {} },
  }
  assert.deepEqual(projectWatchFrame(state, rejected), [])
  assert.deepEqual(methods(projectWatchFrame(state, frame('c', 4, 'accepted'))), ['live.delta'])
  // The 64-entry revision map clears as a whole when a new attempt arrives.
  const evict = createWatchState(CTX)
  for (let index = 0; index < 64; index += 1) {
    projectWatchFrame(evict, frame(`bulk-${index}`, 1, 'x'))
  }
  assert.equal(evict.liveRevisions.size, 64)
  projectWatchFrame(evict, frame('bulk-new', 1, 'x'))
  assert.equal(evict.liveRevisions.size, 1)
  // Previously seen attempts are accepted again after the clear.
  assert.deepEqual(methods(projectWatchFrame(evict, frame('bulk-0', 1, 'again'))), ['live.delta'])
})

test('gap frames reset projection state and history head', () => {
  const state = createWatchState(CTX)
  projectWatchSnapshot(state, snapshot(20))
  projectWatchFrame(state, { type: 'event', event: event('turn/start', { turn: 1 }) })
  projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: { type: 'chunk', attemptId: 'a1', revision: 2, chunk: { type: 'text-delta', index: 0, text: 'x' } },
  })
  const output = projectWatchFrame(state, { type: 'gap', reason: 'native_watch_closed' })
  assert.deepEqual(output, [{
    method: 'history.reset',
    params: { watch_id: 'watch-1', session_id: 'session-1', reason: 'native_watch_closed' },
  }])
  assert.equal(state.historyHead, undefined)
  assert.equal(state.liveRevisions.size, 0)
  assert.equal(state.turn.open, false)
  assert.equal(state.projection.retries.size, 0)
  // The bridge can reset transport-level gaps without emitting history.reset.
  projectWatchFrame(state, { type: 'event', event: event('turn/start', { turn: 1 }) })
  resetWatchState(state)
  assert.equal(state.turn.open, false)
  // The default gap reason mirrors the adapter's projection-loss reason.
  assert.equal(paramsOf(projectWatchFrame(state, { type: 'gap' }), 'history.reset')[0].reason,
    'app-server-watch-gap')
  // The next durable batch starts a fresh from-chain.
  const batch = projectWatchFrame(state, {
    type: 'event',
    event: event('assistant/message', {
      message: { id: 'a1', content: [{ type: 'text', text: 'after gap' }] },
    }, { seq: 21 }),
  })
  assert.equal(paramsOf(batch, 'history.batch')[0].from, undefined)
})

test('history batches chain via the previous message-bearing cursor', () => {
  const state = createWatchState(CTX)
  projectWatchSnapshot(state, snapshot(10))
  const first = projectWatchFrame(state, {
    type: 'event',
    event: event('assistant/message', {
      message: { id: 'a1', content: [{ type: 'text', text: 'one' }] },
    }, { seq: 12 }),
  })
  assert.equal(paramsOf(first, 'history.batch')[0].from, 'seq:10')
  assert.equal(paramsOf(first, 'history.batch')[0].cursor, 'seq:12')
  // Non-message events do not advance the head.
  projectWatchFrame(state, { type: 'event', event: event('turn/start', { turn: 1 }) })
  const second = projectWatchFrame(state, {
    type: 'event', event: event('turn/end', { reason: { kind: 'max-tokens' } }, { seq: 14 }),
  })
  assert.equal(paramsOf(second, 'history.batch')[0].from, 'seq:12')
  assert.equal(paramsOf(second, 'history.batch')[0].cursor, 'seq:14')
})

test('settlement hoist joins a committed message with its matching stream end', () => {
  const state = createWatchState(CTX)
  projectWatchFrame(state, { type: 'event', event: event('turn/start', { turn: 1 }) })
  projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: { type: 'chunk', attemptId: 'a1', revision: 1, chunk: { type: 'text-delta', index: 0, text: 'x' } },
  })
  const held = projectWatchFrame(state, {
    type: 'event',
    event: event('assistant/message', {
      message: { id: 'a1', content: [{ type: 'text', text: 'answer' }] },
    }, { seq: 5 }),
  })
  assert.deepEqual(held, [])
  assert.equal(state.settlementPending, true)
  const flushed = projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: {
      type: 'end',
      attemptId: 'a1',
      revision: 2,
      outcome: { kind: 'committed', eventType: 'assistant/message', seq: 5 },
    },
  })
  assert.deepEqual(methods(flushed), ['history.batch', 'live.ended'])
  const message = paramsOf(flushed, 'history.batch')[0].messages[0]
  assert.equal(message.origin_attempt, 'a1')
  assert.equal(paramsOf(flushed, 'live.ended')[0].committed, true)
  assert.equal(state.settlementPending, false)
})

test('a mismatched settlement flushes un-annotated', () => {
  const state = createWatchState(CTX)
  projectWatchFrame(state, { type: 'event', event: event('turn/start', { turn: 1 }) })
  projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: { type: 'chunk', attemptId: 'a1', revision: 1, chunk: { type: 'text-delta', index: 0, text: 'x' } },
  })
  projectWatchFrame(state, {
    type: 'event',
    event: event('assistant/message', {
      message: { id: 'a1', content: [{ type: 'text', text: 'answer' }] },
    }, { seq: 5 }),
  })
  const flushed = projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: {
      type: 'end',
      attemptId: 'a1',
      revision: 2,
      outcome: { kind: 'committed', eventType: 'assistant/message', seq: 6 },
    },
  })
  assert.deepEqual(methods(flushed), ['history.batch', 'live.ended'])
  assert.equal(paramsOf(flushed, 'history.batch')[0].messages[0].origin_attempt, undefined)
  assert.equal(paramsOf(flushed, 'live.ended')[0].committed_seq, 6)
})

test('pre-annotated settlements and explicit flushes never hold', () => {
  const state = createWatchState(CTX)
  projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: { type: 'chunk', attemptId: 'a1', revision: 1, chunk: { type: 'text-delta', index: 0, text: 'x' } },
  })
  const immediate = projectWatchFrame(state, {
    type: 'event',
    attempt_id: 'a1',
    event: event('assistant/message', {
      message: { id: 'a1', content: [{ type: 'text', text: 'answer' }] },
    }, { seq: 5 }),
  })
  assert.deepEqual(methods(immediate), ['history.batch'])
  assert.equal(paramsOf(immediate, 'history.batch')[0].messages[0].origin_attempt, 'a1')
  // A held settlement is flushed by the explicit flush frame.
  projectWatchFrame(state, {
    type: 'event',
    event: event('assistant/message', {
      message: { id: 'a2', content: [{ type: 'text', text: 'later' }] },
    }, { seq: 8 }),
  })
  assert.equal(state.settlementPending, true)
  const flushed = projectWatchFrame(state, { type: 'flush' })
  assert.deepEqual(methods(flushed), ['history.batch'])
  assert.equal(paramsOf(flushed, 'history.batch')[0].messages[0].origin_attempt, undefined)
  // Flushing an empty hoist emits nothing.
  assert.deepEqual(projectWatchFrame(state, { type: 'flush' }), [])
})

test('a gap flushes a held settlement before resetting the watch', () => {
  const state = createWatchState(CTX)
  projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: { type: 'chunk', attemptId: 'a1', revision: 1, chunk: {} },
  })
  projectWatchFrame(state, {
    type: 'event',
    event: event('assistant/message', {
      message: { id: 'a1', content: [{ type: 'text', text: 'held' }] },
    }, { seq: 4 }),
  })
  const output = projectWatchFrame(state, { type: 'gap', reason: 'native_watch_closed' })
  assert.deepEqual(methods(output), ['history.batch', 'history.reset'])
  assert.equal(paramsOf(output, 'history.batch')[0].cursor, 'seq:4')
  assert.equal(state.settlementPending, false)
})

test('hoisted attempts are bounded and unknown frames are ignored', () => {
  const state = createWatchState(CTX)
  for (let index = 0; index < 64; index += 1) {
    const frame = {
      type: 'assistant-stream',
      frame: { type: 'chunk', attemptId: `a${index}`, revision: 1, chunk: {} },
    }
    projectWatchFrame(state, frame)
  }
  assert.equal(state.attempts.size, 64)
  projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: {
      type: 'chunk', attemptId: 'a-new', revision: 1, chunk: { type: 'text-delta', index: 0, text: 'x' },
    },
  })
  assert.equal(state.attempts.size, 1)
  projectWatchFrame(state, {
    type: 'event',
    event: event('assistant/message', {
      message: { id: 'a1', content: [{ type: 'text', text: 'held' }] },
    }, { seq: 5 }),
  })
  assert.equal(state.settlementPending, true)
  assert.deepEqual(projectWatchFrame(state, { type: 'mystery' }), [])
  assert.deepEqual(projectWatchFrame(state, null), [])
})

test('a snapshot flushes a held settlement before the baseline batch', () => {
  const state = createWatchState(CTX)
  projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: { type: 'chunk', attemptId: 'a1', revision: 1, chunk: {} },
  })
  projectWatchFrame(state, {
    type: 'event',
    event: event('assistant/message', {
      message: { id: 'a1', content: [{ type: 'text', text: 'held' }] },
    }, { seq: 5 }),
  })
  const output = projectWatchSnapshot(state, snapshot(9))
  assert.deepEqual(methods(output), ['history.batch', 'history.batch'])
  assert.equal(paramsOf(output, 'history.batch')[0].cursor, 'seq:5')
  assert.equal(paramsOf(output, 'history.batch')[1].cursor, 'seq:9')
  assert.equal(state.settlementPending, false)
})

test('watch context may be supplied per call', () => {
  const state = createWatchState()
  const output = projectWatchFrame(state, {
    type: 'event', event: event('turn/start', { turn: 1 }),
  }, { watchId: 'w', sessionId: 's' })
  assert.deepEqual(output[0].params, {
    watch_id: 'w', session_id: 's', running: true,
  })
  const stored = createWatchState(CTX)
  assert.deepEqual(projectWatchSnapshot(stored, snapshot(1))[0].params.watch_id, 'watch-1')
})

test('empty attempt ids are filtered before any live state changes', () => {
  const state = createWatchState(CTX)
  const output = projectWatchFrame(state, {
    type: 'assistant-stream',
    frame: { type: 'start', attemptId: '', revision: 1 },
  })
  assert.deepEqual(output, [])
  assert.equal(state.liveRevisions.size, 0)
  assert.equal(state.turn.lastAttempt, undefined)
})

// ---------------------------------------------------------------------------
// Reply correlation (`message_reply.rs`)
// ---------------------------------------------------------------------------

const userEvent = (rpcId, seq) => event('user/message', {
  id: `native-${seq}`, source: { kind: 'user', rpcId }, content: [{ type: 'text', text: 'hi' }],
}, { seq })
const assistantEvent = (id, seq) => event('assistant/message', {
  message: { id, content: [{ type: 'text', text: 'answer' }] },
}, { seq })
const turnEndEvent = seq => event('turn/end', {}, { seq })

test('replies_require_an_exact_submission_and_its_terminal_turn', () => {
  assert.deepEqual(replyEvidence([userEvent('command', 1), assistantEvent('interim', 2)],
    'command'), { state: 'pending' })
  assert.deepEqual(replyEvidence([assistantEvent('answer', 1), turnEndEvent(2)], 'command'),
    { state: 'pending' })
  assert.deepEqual(replyEvidence([
    userEvent('command', 1),
    assistantEvent('interim', 2),
    assistantEvent('answer', 3),
    turnEndEvent(4),
    event('user/message', { source: {} }, { seq: 5 }),
  ], 'command'), {
    state: 'committed',
    message_id: 'answer',
    source_locator: 'dsh:seq:3',
    projection_id: 'whalerein/dsh/v1',
  })
  // A competing human prompt or a duplicate submission makes the reply
  // ambiguous.
  for (const events of [
    [userEvent('command', 1), userEvent('other', 2), assistantEvent('answer', 3), turnEndEvent(4)],
    [userEvent('command', 1), turnEndEvent(2), userEvent('command', 3)],
    [userEvent('command', 1), turnEndEvent(2)],
  ]) {
    assert.deepEqual(replyEvidence(events, 'command'), { state: 'uncertain' })
  }
})

test('non_human_user_message_without_source_kind_is_not_treated_as_competing_prompt', () => {
  const events = [
    event('user/message', {
      source: { kind: 'user', rpcId: 'cmd-1' }, content: 'hi',
    }, { seq: 1 }),
    assistantEvent('a1', 2),
    event('user/message', { source: {}, content: 'system context' }, { seq: 3 }),
    turnEndEvent(4),
  ]
  assert.deepEqual(replyEvidence(events, 'cmd-1'), {
    state: 'committed',
    message_id: 'a1',
    source_locator: 'dsh:seq:2',
    projection_id: 'whalerein/dsh/v1',
  })
})

test('reply evidence maps observation into uncertain and input_required', () => {
  const awaiting = [userEvent('command', 1), assistantEvent('interim', 2)]
  assert.deepEqual(replyEvidence(awaiting, 'command', { running: true, pendingInput: [] }),
    { state: 'pending' })
  assert.deepEqual(replyEvidence(awaiting, 'command', { running: true, pendingInput: ['approval'] }),
    { state: 'input_required', kinds: ['approval'] })
  assert.deepEqual(replyEvidence(awaiting, 'command', { running: false }), { state: 'uncertain' })
  assert.deepEqual(replyEvidence([], 'command', { running: false }), { state: 'uncertain' })
  // `pending` means the source observed the submission; an unobserved id is
  // not pending (and never input_required) even while the session runs.
  assert.deepEqual(replyEvidence([], 'command', { running: true }), { state: 'uncertain' })
  assert.deepEqual(replyEvidence([], 'command'), { state: 'pending' })
  assert.deepEqual(replyEvidence([], 'command', { running: true, pendingInput: ['approval'] }),
    { state: 'uncertain' })
  // Empty pending input is not a reason to report input_required.
  assert.deepEqual(
    replyEvidence(awaiting, 'command', { running: true, pendingInput: null }),
    { state: 'pending' },
  )
  // An assistant message that projects to nothing cannot bind a reply.
  const unprojected = event('assistant/message', {
    message: { id: 'a', content: [] },
  }, { seq: 2 })
  assert.deepEqual(replyEvidence([
    userEvent('command', 1), unprojected, turnEndEvent(3),
  ], 'command'), { state: 'uncertain' })
})

test('createReplyScanner streams a paged scan and matches evidence', () => {
  const scanner = createReplyScanner()
  scanner.observe(userEvent('command', 1))
  scanner.observe({ seq: 2 })
  scanner.observe(assistantEvent('answer', 3))
  assert.deepEqual(scanner.evidence('command'), { state: 'pending' })
  scanner.observe(turnEndEvent(4))
  assert.deepEqual(scanner.evidence('command'), {
    state: 'committed',
    message_id: 'answer',
    source_locator: 'dsh:seq:3',
    projection_id: 'whalerein/dsh/v1',
  })
})

test('reply scanner ignores unrelated durable events', () => {
  const scanner = createReplyScanner()
  scanner.observe(event('turn/start', { turn: 1 }))
  scanner.observe(event('step/end', {}))
  scanner.observe(null)
  assert.deepEqual(scanner.evidence('command'), { state: 'pending' })
})

test('user event without a source kind is ignored by reply correlation', () => {
  const events = [
    event('user/message', { id: 'x', source: { kind: 'plan-mode' } }, { seq: 1 }),
    userEvent('command', 2),
    assistantEvent('answer', 3),
    turnEndEvent(4),
  ]
  assert.equal(replyEvidence(events, 'command').message_id, 'answer')
})

test('mid-turn watch open preserves turn.open for stream end and interrupted settlements', () => {
  const wireCtx = { watch_id: CTX.watchId, session_id: CTX.sessionId }
  const snapshotWithActiveAttempt = () => {
    const state = createWatchState(CTX)
    projectWatchSnapshot(state, {
      cursor: 10,
      records: [],
      assistantStream: {
        revision: 1,
        activeAttempt: { attemptId: 'a1', turn: 1, step: 1, stream: [] },
      },
    })
    return state
  }

  // (a1) Abandoned stream end after mid-turn snapshot emits live.ended(committed: false).
  {
    const state = snapshotWithActiveAttempt()
    const out = projectWatchFrame(state, {
      type: 'assistant-stream',
      frame: {
        type: 'end',
        attemptId: 'a1',
        revision: 2,
        outcome: { kind: 'abandoned' },
      },
    })
    assert.deepEqual(paramsOf(out, 'live.ended'), [{
      ...wireCtx,
      attempt: 'a1',
      committed: false,
    }])
  }

  // (a2) Committed assistant/message stream end after mid-turn snapshot emits live.ended(committed: true).
  {
    const state = snapshotWithActiveAttempt()
    const out = projectWatchFrame(state, {
      type: 'assistant-stream',
      frame: {
        type: 'end',
        attemptId: 'a1',
        revision: 2,
        outcome: { kind: 'committed', eventType: 'assistant/message', seq: 11 },
      },
    })
    assert.deepEqual(paramsOf(out, 'live.ended'), [{
      ...wireCtx,
      attempt: 'a1',
      committed: true,
      committed_seq: 11,
    }])
  }

  // (b) Interrupted assistant/message after mid-turn snapshot emits live.ended(committed: false).
  {
    const state = snapshotWithActiveAttempt()
    const out = projectWatchFrame(state, {
      type: 'event',
      attempt_id: 'a1',
      event: event('assistant/message', {
        interrupted: true,
        message: { id: 'msg-1', content: [{ type: 'text', text: 'partial' }] },
      }, { seq: 11 }),
    })
    assert.deepEqual(paramsOf(out, 'live.ended'), [{
      ...wireCtx,
      attempt: 'a1',
      committed: false,
    }])
  }

  // (c) Watch opened mid-turn between attempts (no activeAttempt), then start -> end.
  {
    const state = createWatchState(CTX)
    projectWatchSnapshot(state, { cursor: 10, records: [] })
    projectWatchFrame(state, {
      type: 'assistant-stream',
      frame: { type: 'start', attemptId: 'a2', revision: 1, turn: 1, step: 2 },
    })
    const out = projectWatchFrame(state, {
      type: 'assistant-stream',
      frame: {
        type: 'end',
        attemptId: 'a2',
        revision: 2,
        outcome: { kind: 'abandoned' },
      },
    })
    assert.deepEqual(paramsOf(out, 'live.ended'), [{
      ...wireCtx,
      attempt: 'a2',
      committed: false,
    }])
  }

  // (d) Late stream end after turn/end is STILL ignored.
  {
    const state = snapshotWithActiveAttempt()
    const ended = projectWatchFrame(state, {
      type: 'event',
      event: event('turn/end', { turn: 1, reason: { kind: 'error' } }, { seq: 12 }),
    })
    assert.equal(paramsOf(ended, 'live.ended')[0].committed, false)
    const late = projectWatchFrame(state, {
      type: 'assistant-stream',
      frame: {
        type: 'end',
        attemptId: 'a1',
        revision: 2,
        outcome: { kind: 'committed', eventType: 'assistant/message', seq: 11 },
      },
    })
    assert.deepEqual(late, [])
  }
})
