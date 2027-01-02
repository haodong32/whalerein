import assert from 'node:assert/strict'
import test from 'node:test'

import { contentBlocks, createProjection, projectMessages } from '../src/projector.js'
import { PAGE_BUDGET } from '../src/session-values.js'
import { createSessionWatches } from '../src/session-watches.js'
import { createSessions } from '../src/sessions.js'

function peer() {
  const close = new AbortController()
  return { signal: close.signal, close, cleanups: new Set(), notify() {} }
}

function native(seq, type, data) {
  return { type, seq, time: 1_000 + seq, data }
}

const wireRecord = event => ({ type: 'event', event })

const serializedBytes = value => Buffer.byteLength(JSON.stringify(value))

function one(record) {
  return projectMessages(createProjection(), record)[0]
}

/** Native reverse paging: `beforeSeq` is exclusive, `throughSeq` pins the cut. */
function pageReader(records, head = records.at(-1)?.event.seq ?? 0) {
  return async ({ throughSeq, beforeSeq, maxMessages }) => {
    const upper = throughSeq ?? head
    const filtered = records.filter(record =>
      record.event.seq <= upper && (beforeSeq === undefined || record.event.seq < beforeSeq))
    const slice = filtered.slice(-maxMessages)
    return { cursor: upper, records: slice, hasMore: slice.length < filtered.length }
  }
}

const SINGLE_TEXT = 'a'.repeat(8_250_000)

function multiPartContent() {
  return Array.from({ length: 70 }, (_, index) => {
    const prefix = `[${String(index).padStart(2, '0')}]`
    return { type: 'text', text: prefix + 'b'.repeat(120 * 1024 - prefix.length) }
  })
}

const HUGE_CASES = [
  ['single 8.25 MB text part', [{ type: 'text', text: SINGLE_TEXT }]],
  ['70 x 120 KiB text parts', multiPartContent()],
]

const noticeBlocks = message => (message.blocks ?? []).filter(block =>
  block.type === 'notice' && block.summary === 'Content truncated to the history page budget')

const textBlocks = message => (message.blocks ?? []).filter(block => block.type === 'text')

test('projected oversized prompts stay within the page budget with bounded text and blocks', () => {
  for (const [label, content] of HUGE_CASES) {
    for (const role of ['user', 'assistant']) {
      const record = role === 'user'
        ? native(1, 'user/message', {
          id: 'native-huge', source: { kind: 'user', rpcId: 'rpc-huge' }, content,
        })
        : native(1, 'assistant/message', { message: { id: 'a-huge', content } })
      const message = one(record)
      const bytes = serializedBytes(message)
      assert.ok(bytes <= PAGE_BUDGET, `${label} ${role}: message ${bytes} exceeds PAGE_BUDGET ${PAGE_BUDGET}`)
      assert.ok(bytes < 4 * 1024 * 1024, `${label} ${role}: message ${bytes} is not safely below the page budget`)
      assert.equal(message.role, role)
      assert.equal(message.message_id, role === 'user' ? 'rpc-huge' : 'a-huge')
      // Text fallback is bounded instead of duplicating the whole prompt.
      assert.ok(typeof message.text === 'string' && message.text.length < 4 * 1024 * 1024)
      assert.ok(Buffer.byteLength(JSON.stringify(message.text)) < 3 * 1024 * 1024)
      const expectedPrefix = label.startsWith('70') ? '[00]' : 'a'
      assert.ok(message.text.startsWith(expectedPrefix), `${label} ${role}: text fallback prefix`)
      // Blocks carry the bounded visible content plus the explicit notice.
      const texts = textBlocks(message)
      assert.ok(texts.length >= 1, `${label} ${role}: no text block retained`)
      assert.equal(texts[0].text.length, label.startsWith('70') ? 120 * 1024 : 128 * 1024)
      assert.ok(texts[0].text.startsWith(label.startsWith('70') ? '[00]' : 'a'))
      assert.ok(noticeBlocks(message).length >= 1, `${label} ${role}: truncation notice missing`)
      if (label.startsWith('70')) {
        assert.ok(texts.length < 70, `${label} ${role}: every part was retained (${texts.length})`)
        assert.ok(texts.length >= 2)
        assert.ok(texts[1].text.startsWith('[01]'), 'retained blocks keep source order and content')
        assert.ok(message.text.startsWith('a') || message.text.startsWith('[00]'))
      }
    }
  }
})

test('contentBlocks bounds total content across many parts and appends the truncation notice', () => {
  const content = multiPartContent()
  const blocks = contentBlocks(content)
  assert.ok(blocks.length < content.length, `retained ${blocks.length} of ${content.length} blocks`)
  const texts = blocks.filter(block => block.type === 'text')
  assert.ok(texts.length >= 2)
  for (let index = 0; index < texts.length; index += 1) {
    assert.equal(texts[index].text, content[index].text, `block ${index} changed`)
  }
  assert.equal(blocks.at(-1).summary, 'Content truncated to the history page budget')
  assert.ok(serializedBytes(blocks) < 3 * 1024 * 1024)

  // Single oversized part still uses the existing per-block 128 KiB bound.
  const single = contentBlocks([{ type: 'text', text: SINGLE_TEXT }])
  assert.equal(single[0].text.length, 128 * 1024)
  assert.equal(single[1].summary, 'Content truncated to the history page budget')
})

test('normal text and blocks keep their exact parity', () => {
  const content = [
    { type: 'text', text: 'hello ' },
    { type: 'reasoning', text: 'why' },
    { type: 'text', text: 'world' },
  ]
  const user = one(native(7, 'user/message', {
    id: 'native-7', source: { kind: 'user', rpcId: 'rpc-7' }, content,
  }))
  assert.deepEqual(user, {
    message_id: 'rpc-7',
    role: 'user',
    authored_at_unix_ms: 1_007,
    text: 'hello world',
    delivery_id: 'rpc-7',
    blocks: [
      { type: 'text', text: 'hello ' },
      { type: 'reasoning', text: 'why' },
      { type: 'text', text: 'world' },
    ],
  })
  const assistant = one(native(8, 'assistant/message', {
    message: { id: 'a-8', content: [{ type: 'text', text: 'The tests pass.' }] },
  }))
  assert.deepEqual(assistant, {
    message_id: 'a-8',
    role: 'assistant',
    authored_at_unix_ms: 1_008,
    text: 'The tests pass.',
    blocks: [{ type: 'text', text: 'The tests pass.' }],
  })
  const attachmentOnly = one(native(9, 'user/message', {
    id: 'native-9',
    source: { kind: 'user', rpcId: 'rpc-9' },
    content: [{ type: 'image', attachment: { attachmentId: 'sha256:x', mediaType: 'image/png' } }],
  }))
  assert.equal(attachmentOnly.text, '')
  assert.equal(attachmentOnly.blocks[0].type, 'attachment')
})

function historyFixture(content) {
  const records = [
    native(1, 'user/message', {
      id: 'native-old', source: { kind: 'user', rpcId: 'rpc-old' },
      content: [{ type: 'text', text: 'earlier prompt' }],
    }),
    native(2, 'turn/start', { turn: 1 }),
    native(3, 'assistant/message', { message: { id: 'a-old', content: [{ type: 'text', text: 'earlier answer' }] } }),
    native(4, 'turn/end', { turn: 1, reason: { kind: 'completed' } }),
    native(5, 'user/message', {
      id: 'native-huge', source: { kind: 'user', rpcId: 'rpc-huge' }, content,
    }),
  ]
  const wireRecords = records.map(wireRecord)
  const controller = {
    state: async () => ({ active: true, running: false, queue: [], pendingInput: [] }),
    events: async request => pageReader(wireRecords)(request),
  }
  const api = createSessions({
    get: key => key === 'sessionController' ? controller : undefined,
  })
  const call = (params = {}) => api.methods['session.history']({ session_id: 'session-test', ...params }, peer())
  return { api, call }
}

test('history pages oversized prompts within the page budget with and without max_bytes', async () => {
  for (const [label, content] of HUGE_CASES) {
    for (const params of [
      { limit: 100, max_bytes: 384 * 1024 },
      { limit: 100 },
    ]) {
      const fixture = historyFixture(content)
      const page = await fixture.call(params)
      // With max_bytes the trimmed page keeps only the newest (large) row; the
      // untrimmed page retains every row. Both must fit the wire page budget.
      assert.deepEqual(page.messages.map(message => message.message_id),
        params.max_bytes ? ['rpc-huge'] : ['rpc-old', 'a-old', 'rpc-huge'],
        `${label} ${JSON.stringify(params)}`)
      const pageBytes = Buffer.byteLength(JSON.stringify(page.messages))
      assert.ok(pageBytes < PAGE_BUDGET, `${label} ${JSON.stringify(params)}: page ${pageBytes} exceeds the page budget`)
      const huge = page.messages.at(-1)
      assert.ok(serializedBytes(huge) <= PAGE_BUDGET)
      assert.ok(noticeBlocks(huge).length >= 1)
      assert.ok(huge.text.length < SINGLE_TEXT.length && huge.text.length < 4 * 1024 * 1024)
      // Forward repair reaches the bounded message as well.
      const ids = []
      let cursor
      for (let pages = 0; pages < 10; pages += 1) {
        const forward = await fixture.call({
          limit: 1, ...(cursor === undefined ? { after_seq: -1 } : { cursor }),
        })
        assert.ok(Buffer.byteLength(JSON.stringify(forward.messages)) < PAGE_BUDGET)
        ids.push(...forward.messages.map(message => message.message_id))
        if (!forward.has_more) break
        cursor = forward.next_cursor
      }
      assert.deepEqual(ids, ['rpc-old', 'a-old', 'rpc-huge'], `${label} ${JSON.stringify(params)} forward drain`)
      fixture.api.close()
    }
  }
})

function followFrames(frames, { hold = true } = {}) {
  return (_request, signal) => {
    let index = 0
    return {
      [Symbol.asyncIterator]() { return this },
      async next() {
        if (index < frames.length) return { done: false, value: frames[index++] }
        if (!hold) return { done: true, value: undefined }
        return await new Promise(resolve => {
          signal.addEventListener('abort', () => resolve({ done: true, value: undefined }), { once: true })
        })
      },
      async return() { return { done: true, value: undefined } },
    }
  }
}

async function waitFor(frames, predicate, timeoutMs = 1_500) {
  const deadline = Date.now() + timeoutMs
  while (!frames.some(predicate)) {
    if (Date.now() >= deadline) break
    await new Promise(resolve => setTimeout(resolve, 1))
  }
}

test('a live watch delivers the accepted oversized prompt as a bounded history batch, not an event_too_large gap', async () => {
  for (const [label, content] of HUGE_CASES) {
    const c = peer()
    const frames = []
    c.notify = (topic, payload) => frames.push({ topic, payload })
    const huge = native(5, 'user/message', {
      id: 'native-huge', source: { kind: 'user', rpcId: 'rpc-huge' }, content,
    })
    const watches = createSessionWatches({
      follow: followFrames([
        { type: 'snapshot', cursor: 4, hasMore: true, records: [] },
        { type: 'event', event: huge },
      ]),
    })
    const reply = await watches.watch({ session_id: 'session-test' }, c)
    await waitFor(frames, frame => (frame.topic === 'history.batch'
      && frame.payload.messages.some(message => message.message_id === 'rpc-huge'))
      || frame.topic === 'session.gap')
    assert.equal(frames.some(frame => frame.topic === 'session.gap'), false,
      `${label}: ${JSON.stringify(frames.filter(frame => frame.topic === 'session.gap'))}`)
    const batch = frames.find(frame => frame.topic === 'history.batch'
      && frame.payload.messages.some(message => message.message_id === 'rpc-huge'))
    assert.ok(batch, `${label}: bounded accepted message was not delivered`)
    assert.ok(Buffer.byteLength(JSON.stringify({ method: batch.topic, params: batch.payload })) <= PAGE_BUDGET)
    const delivered = batch.payload.messages.find(message => message.message_id === 'rpc-huge')
    assert.ok(serializedBytes(delivered) <= PAGE_BUDGET)
    assert.ok(noticeBlocks(delivered).length >= 1)
    const visible = textBlocks(delivered).map(block => block.text).join('')
    assert.ok(visible.startsWith('a') || visible.startsWith('[00]'), 'Hub-visible block content retained')
    assert.ok(visible.length > 0)
    watches.unwatch({ watch_id: reply.watch_id }, c)
  }
})
