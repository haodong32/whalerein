import assert from 'node:assert/strict'
import test from 'node:test'

import { aggregateTurns } from '../src/history.js'
import { createProjection } from '../src/projector.js'
import { PAGE_BUDGET } from '../src/session-values.js'
import { createSessions } from '../src/sessions.js'

// Bounded per-message aggregate budget for one folded DSH turn, measured on
// the serialized projected message. Well below the 8 MiB page/frame budget.
const AGGREGATE_BUDGET = 2 * 1024 * 1024

function peer() {
  const close = new AbortController()
  return { signal: close.signal, close, cleanups: new Set(), notify() {} }
}

function native(seq, type, data) {
  return { type, seq, time: 1_000 + seq, data }
}

const wireRecord = event => ({ type: 'event', event })

const serializedBytes = value => Buffer.byteLength(JSON.stringify(value))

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

/**
 * A single DSH turn with `calls` tool calls, each producing a bounded tool
 * result. With 4 KiB results the folded assistant message grows without bound
 * because every result is retained.
 */
function denseRecords(calls, { resultBytes = 4096, resultFill = 'x', withTurnEnd = true } = {}) {
  const records = [
    native(0, 'user/message', {
      id: 'native-rpc-1',
      source: { kind: 'user', rpcId: 'rpc-1' },
      content: [{ type: 'text', text: 'run a long task' }],
    }),
    native(1, 'turn/start', { turn: 1 }),
  ]
  let seq = 2
  for (let index = 0; index < calls; index += 1) {
    records.push(native(seq++, 'tool/call', {
      callId: `call-${index}`,
      name: 'bash',
      arguments: { command: `echo ${index}` },
    }))
    const prefix = `${index}:`
    const body = resultFill.repeat(Math.max(0, resultBytes - prefix.length))
    records.push(native(seq++, 'tool/result', {
      callId: `call-${index}`,
      message: {
        id: `tr-${index}`,
        isError: false,
        content: [{ type: 'text', text: `${prefix}${body}` }],
      },
    }))
  }
  records.push(native(seq++, 'assistant/message', {
    message: { id: 'a1', content: [{ type: 'text', text: 'final answer' }] },
  }))
  if (withTurnEnd) {
    records.push(native(seq, 'turn/end', { turn: 1, reason: { kind: 'completed' } }))
  }
  return records
}

function fixtureFor(events) {
  const records = events.map(wireRecord)
  const controller = {
    state: async () => ({ active: true, running: false, queue: [], pendingInput: [] }),
    events: async request => pageReader(records)(request),
  }
  const api = createSessions({
    get: key => key === 'sessionController' ? controller : undefined,
  })
  const call = (params = {}) => api.methods['session.history']({ session_id: 'session-test', ...params }, peer())
  return { api, call }
}

function toolBlocks(message) {
  return (message.blocks ?? []).filter(block => block.type === 'tool_activity')
}

const resultText = block => block.result?.find(part => part.type === 'text')?.text ?? ''

test('aggregateTurns bounds one dense tool turn while preserving the final answer and newest results', () => {
  const records = denseRecords(2100)
  const entries = aggregateTurns(records, createProjection())
  assert.deepEqual(entries.map(entry => entry.message.message_id), ['rpc-1', 'a1'])
  const assistant = entries[1].message
  const bytes = serializedBytes(assistant)
  assert.ok(bytes <= AGGREGATE_BUDGET, `aggregate message ${bytes} exceeds ${AGGREGATE_BUDGET}`)
  assert.ok(bytes < PAGE_BUDGET, `aggregate message ${bytes} exceeds the page budget`)

  // Every tool row stays present; only oldest/oversized result texts are
  // compacted to a bounded marker.
  const tools = toolBlocks(assistant)
  assert.equal(tools.length, 2100)
  const newest = resultText(tools.at(-1))
  assert.equal(newest.length, 4096)
  assert.ok(newest.endsWith('x'.repeat(1024)), 'newest activity keeps its full result text')
  const oldest = resultText(tools[0])
  assert.ok(oldest.length < 4096, 'oldest tool result text is compacted')
  assert.match(oldest, /omitted/)
  const full = tools.filter(block => resultText(block).length === 4096).length
  assert.ok(full > 0 && full < 2100, `expected a mix of retained and compacted results, got ${full}`)
  // Newest results are kept in source order after the compacted oldest ones.
  assert.equal(resultText(tools[2099]).length, 4096)
  assert.ok(resultText(tools[0]).length < 200)

  // The final answer text survives and the omission is visible as a notice.
  assert.equal(assistant.text, 'final answer')
  assert.ok(assistant.blocks.some(block => block.type === 'text' && block.text === 'final answer'))
  const omission = assistant.blocks.find(block => block.type === 'notice' && block.category === 'omission')
  assert.ok(omission, 'expected an omission notice for compacted tool output')
  assert.match(omission.summary, /omitted/)
  assert.match(omission.summary, /tool output/)
})

test('aggregateTurns compacts a still-open dense turn when it is finalized at the end of a stream', () => {
  const entries = aggregateTurns(denseRecords(2100, { withTurnEnd: false }), createProjection())
  const assistant = entries.at(-1).message
  const bytes = serializedBytes(assistant)
  assert.ok(bytes <= AGGREGATE_BUDGET, `open aggregate message ${bytes} exceeds ${AGGREGATE_BUDGET}`)
  assert.ok(assistant.blocks.some(block => block.type === 'notice' && block.category === 'omission'))
  assert.equal(assistant.text, 'final answer')
})

test('aggregateTurns leaves normal dense turns byte-identical without compaction', () => {
  const records = denseRecords(5)
  const entries = aggregateTurns(records, createProjection())
  const assistant = entries[1].message
  const tools = toolBlocks(assistant)
  assert.equal(tools.length, 5)
  for (let index = 0; index < 5; index += 1) {
    const text = resultText(tools[index])
    assert.equal(text.length, 4096, `normal result ${index} must be unchanged`)
    assert.ok(text.startsWith(`${index}:`))
  }
  assert.equal(assistant.text, 'final answer')
  assert.equal(assistant.blocks.some(block => block.type === 'notice' && block.category === 'omission'), false)
  assert.equal(serializedBytes(assistant), serializedBytes({
    message_id: assistant.message_id,
    role: assistant.role,
    authored_at_unix_ms: assistant.authored_at_unix_ms,
    text: 'final answer',
    blocks: assistant.blocks,
  }))
})

test('aggregateTurns preserves the final answer block while trimming older text-heavy content', () => {
  const records = [native(0, 'turn/start', { turn: 1 })]
  for (let index = 0; index < 30; index += 1) {
    records.push(native(index + 1, 'assistant/message', {
      message: {
        id: `a-${index}`,
        content: [{ type: 'text', text: `part ${index} ` + 't'.repeat(100 * 1024) }],
      },
    }))
  }
  records.push(native(31, 'assistant/message', {
    message: { id: 'a-final', content: [{ type: 'text', text: 'FINAL ANSWER' }] },
  }))
  records.push(native(32, 'turn/end', { turn: 1, reason: { kind: 'completed' } }))

  const assistant = aggregateTurns(records, createProjection())[0].message
  const bytes = serializedBytes(assistant)
  assert.ok(bytes <= AGGREGATE_BUDGET, `text-heavy aggregate ${bytes} exceeds ${AGGREGATE_BUDGET}`)
  // The newest answer text block stays intact; the duplicate text fallback is
  // trimmed from the front and still ends with the final answer.
  assert.equal(assistant.blocks.some(block => block.type === 'text' && block.text === 'FINAL ANSWER'), true)
  assert.ok(assistant.text.endsWith('FINAL ANSWER'))
  assert.equal(assistant.text.includes('part 0 '), false)
  const textBlocks = assistant.blocks.filter(block => block.type === 'text')
  assert.equal(textBlocks.filter(block => block.text === 'FINAL ANSWER').length, 1)
  assert.ok(textBlocks.slice(0, -1).every(block =>
    block.text === 'Earlier content omitted (truncated) to fit the history page budget'))
  const omission = assistant.blocks.find(block => block.type === 'notice' && block.category === 'omission')
  assert.ok(omission, 'expected an omission notice for compacted text-heavy content')
  assert.match(omission.summary, /content blocks omitted/)
  assert.match(omission.summary, /assistant text omitted/)
})

test('history pages a 2100-result dense turn within the page budget with and without max_bytes', async () => {
  const records = denseRecords(2100)
  for (const params of [
    { limit: 100, max_bytes: 384 * 1024 },
    { limit: 100 },
    { limit: 1, max_bytes: 384 * 1024 },
    { limit: 1 },
  ]) {
    const fixture = fixtureFor(records)
    const page = await fixture.call(params)
    // A trimmed page keeps only the newest large row; the untrimmed page keeps
    // both rows. Either way the page must fit the wire budget.
    assert.deepEqual(page.messages.map(message => message.message_id),
      params.max_bytes || params.limit === 1 ? ['a1'] : ['rpc-1', 'a1'], JSON.stringify(params))
    const pageBytes = Buffer.byteLength(JSON.stringify(page.messages))
    assert.ok(pageBytes < PAGE_BUDGET, `${JSON.stringify(params)} page ${pageBytes} exceeds the page budget`)
    const assistant = page.messages.at(-1)
    assert.ok(serializedBytes(assistant) <= AGGREGATE_BUDGET)
    const omission = assistant.blocks.find(block => block.type === 'notice' && block.category === 'omission')
    assert.ok(omission, `expected an omission notice for ${JSON.stringify(params)}`)
    assert.match(omission.summary, /omitted/)
    assert.equal(assistant.text, 'final answer')
    assert.ok(assistant.blocks.some(block => block.type === 'text' && block.text === 'final answer'))
    const tools = toolBlocks(assistant)
    assert.equal(resultText(tools.at(-1)).length, 4096, 'newest tool result retained')
    assert.ok(resultText(tools[0]).length < 4096, 'oldest tool result compacted')
    fixture.api.close()
  }
})

test('forward history returns the bounded dense turn', async () => {
  const fixture = fixtureFor(denseRecords(2100))
  const page = await fixture.call({ limit: 100, after_seq: -1 })
  assert.deepEqual(page.messages.map(message => message.message_id), ['rpc-1', 'a1'])
  assert.ok(Buffer.byteLength(JSON.stringify(page.messages)) < PAGE_BUDGET)
  assert.ok(serializedBytes(page.messages[1]) <= AGGREGATE_BUDGET)
  const omission = page.messages[1].blocks.find(block => block.type === 'notice' && block.category === 'omission')
  assert.ok(omission)
  fixture.api.close()
})

test('a turn with more tiny tool results than the old 64-batch chase limit still pages', async () => {
  // ~6,500 tool calls => ~13,000 raw events in one turn. The folded message is
  // only ~1-2 MiB, so it must not fail as an unrepresentable page merely
  // because the turn-boundary chase used to stop after 64 * 200 raw events.
  const records = denseRecords(6500, { resultBytes: 32, resultFill: 'y' })
  const fixture = fixtureFor(records)
  const page = await fixture.call({ limit: 100, max_bytes: 384 * 1024 })
  // max_bytes trims the small user row; the newest folded turn is retained.
  assert.deepEqual(page.messages.map(message => message.message_id), ['a1'])
  const pageBytes = Buffer.byteLength(JSON.stringify(page.messages))
  assert.ok(pageBytes < PAGE_BUDGET, `tiny-result page ${pageBytes} exceeds the page budget`)
  const assistant = page.messages.at(-1)
  assert.equal(assistant.message_id, 'a1')
  assert.equal(assistant.text, 'final answer')
  assert.equal(toolBlocks(assistant).length, 6500)
  fixture.api.close()
})
