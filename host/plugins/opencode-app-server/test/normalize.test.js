import assert from 'node:assert/strict'
import { test } from 'node:test'

import {
  approvalFromPermission, attachmentContent, blockFromPart, displayText, normalizeMessage,
  normalizeModelCatalog, normalizeSessionSummary, sanitizeName, toolActivity,
} from '../src/normalize.js'

test('normalizes a session summary', () => {
  const summary = normalizeSessionSummary(
    { id: 's1', title: 'Fix it', time: { created: 1, updated: 42 }, directory: '/repo' },
    { directory: '/repo', running: true, needsConfirmation: true },
  )
  assert.deepEqual(summary, {
    session_id: 's1',
    title: 'Fix it',
    cwd: '/repo',
    updated_at_unix_ms: 42,
    running: true,
    queued_prompts: 0,
    archived: false,
    needs_confirmation: true,
  })
  const bare = normalizeSessionSummary({ id: 7 }, {})
  assert.equal(bare.session_id, '')
  assert.equal(bare.title, '')
  assert.equal(bare.updated_at_unix_ms, 0)
  assert.equal(bare.running, false)
  assert.equal(Object.hasOwn(bare, 'cwd'), false)
  const negative = normalizeSessionSummary({ id: 's', time: { updated: -5 } }, { directory: '' })
  assert.equal(negative.updated_at_unix_ms, 0)
  assert.equal(Object.hasOwn(negative, 'cwd'), false)
})

test('projects user and assistant messages with delivery/attempt ids', () => {
  const user = normalizeMessage({
    info: { id: 'u1', role: 'user', time: { created: 10 } },
    parts: [{ type: 'text', text: 'hello' }, { type: 'text', text: 'again' }],
  })
  assert.deepEqual(user, {
    message_id: 'u1',
    role: 'user',
    authored_at_unix_ms: 10,
    text: 'hello\nagain',
    delivery_id: 'u1',
    blocks: [{ type: 'text', text: 'hello' }, { type: 'text', text: 'again' }],
  })
  const assistant = normalizeMessage({
    info: { id: 'a1', role: 'assistant', time: { created: 11, completed: 12 }, finish: 'stop' },
    parts: [{ type: 'reasoning', text: 'think' }, { type: 'text', text: 'done' }],
  })
  assert.equal(assistant.role, 'assistant')
  assert.equal(assistant.origin_attempt, 'a1')
  assert.equal(assistant.text, 'done')
  assert.deepEqual(assistant.blocks, [{ type: 'reasoning', text: 'think' }, { type: 'text', text: 'done' }])
  const empty = normalizeMessage({ info: { id: 'a2', role: 'assistant', time: { created: 1 } }, parts: [] })
  assert.equal(empty.text, '')
  assert.equal(Object.hasOwn(empty, 'blocks'), false)
  assert.equal(normalizeMessage(null), null)
  assert.equal(normalizeMessage({}), null)
  const unknown = normalizeMessage({ info: { id: 'x', role: 'system', time: { created: 1 } } })
  assert.equal(unknown.role, 'notice')
  assert.equal(unknown.text, '')
  assert.equal(unknown.blocks[0].category, 'unsupported_content')
})

test('drops synthetic/ignored text and internal parts, keeps notices and attachments', () => {
  assert.equal(blockFromPart({ type: 'text', text: 'context', synthetic: true }), null)
  assert.equal(blockFromPart({ type: 'text', text: 'context', ignored: true }), null)
  assert.equal(blockFromPart({ type: 'text', text: '' }), null)
  assert.equal(blockFromPart({ type: 'reasoning', text: '' }), null)
  assert.deepEqual(blockFromPart({ type: 'retry', error: { data: { responseBody: 'secret' } } }), {
    type: 'notice', category: 'retry', state: 'scheduled', summary: 'Model request retry scheduled',
  })
  assert.deepEqual(blockFromPart({ type: 'compaction', auto: true }), {
    type: 'notice', category: 'compaction', state: 'completed',
  })
  for (const type of ['step-start', 'step-finish', 'snapshot', 'patch', 'agent', 'subtask', 'mystery']) {
    assert.equal(blockFromPart({ type }), null, type)
  }
  assert.equal(blockFromPart(null), null)
  assert.equal(blockFromPart({}), null)
  const file = blockFromPart({
    type: 'file',
    mime: 'IMAGE/PNG',
    filename: 'shots/shot one.png',
  })
  assert.deepEqual(file, {
    type: 'attachment',
    media_type: 'image/png',
    name: 'shot one.png',
    size: 0,
    available: false,
    native: null,
  })
  assert.equal(attachmentContent({ mime: 'not a mime', url: 'https://x/y.bin' }).media_type, 'application/octet-stream')
  assert.equal(attachmentContent({ filename: '' }).name, 'attachment')
  assert.equal(attachmentContent(undefined).name, 'attachment')
})

test('maps every tool state to a ToolActivity block', () => {
  const pending = toolActivity({
    type: 'tool',
    callID: 'call-1',
    tool: 'bash',
    state: { status: 'pending', input: { command: 'secret' }, raw: 'secret' },
  })
  assert.deepEqual(pending, {
    type: 'tool_activity', call_id: 'call-1', name: 'bash', outcome: 'unspecified', stages: ['preparation'],
  })
  const running = toolActivity({
    type: 'tool', callID: 'call-1', tool: 'bash',
    state: { status: 'running', input: {}, title: 'echo hello', time: { start: 1 } },
  })
  assert.equal(running.summary, 'echo hello')
  assert.deepEqual(running.stages, ['preparation', 'execution'])
  assert.equal(running.outcome, 'unspecified')

  const completed = toolActivity({
    type: 'tool', callID: 'call-2', tool: 'bash',
    state: {
      status: 'completed',
      input: {},
      title: 'echo hi',
      output: 'hi\n',
      metadata: {},
      time: { start: 1, end: 2 },
      attachments: [{ type: 'file', mime: 'text/plain', filename: 'out.txt' }, { type: 'other' }],
    },
  })
  assert.deepEqual(completed.stages, ['preparation', 'execution', 'settlement'])
  assert.equal(completed.outcome, 'succeeded')
  assert.deepEqual(completed.result, [
    { type: 'text', text: 'hi\n' },
    { type: 'attachment', media_type: 'text/plain', name: 'out.txt', size: 0, available: false, native: null },
  ])
  const completedEmpty = toolActivity({
    type: 'tool', callID: 'c', tool: 'bash', state: { status: 'completed', output: '' },
  })
  assert.equal(Object.hasOwn(completedEmpty, 'result'), false)
  assert.equal(completedEmpty.summary, undefined)

  const failed = toolActivity({
    type: 'tool', callID: 'call-3', tool: 'bash', state: { status: 'error', error: 'permission denied' },
  })
  assert.equal(failed.outcome, 'failed')
  assert.equal(failed.failure_code, 'tool_error')
  assert.deepEqual(failed.result, [{ type: 'text', text: 'permission denied' }])
  const failedEmpty = toolActivity({ type: 'tool', state: { status: 'error', error: '' } })
  assert.equal(Object.hasOwn(failedEmpty, 'result'), false)
  assert.equal(failedEmpty.name, 'tool')
  assert.equal(failedEmpty.call_id, '')
})

test('normalizes the provider catalog without inventing reasoning efforts', () => {
  const catalog = normalizeModelCatalog({
    providers: [
      { id: 'fake', name: 'Fake', models: { 'fake-model': { id: 'fake-model', name: 'Fake Model' } } },
      { id: 'second', models: { m1: { name: 'One' }, m2: {} } },
      { id: 'empty', name: 'Empty', models: {} },
      { models: {} },
    ],
    default: { fake: 'fake-model' },
  })
  assert.deepEqual(catalog.groups, [
    { id: 'fake', name: 'Fake', models: [{ id: 'fake-model', name: 'Fake Model' }] },
    { id: 'second', name: 'second', models: [{ id: 'm1', name: 'One' }, { id: 'm2', name: 'm2' }] },
  ])
  assert.deepEqual(catalog.default_selection, { provider: 'fake', model: 'fake-model' })
  assert.deepEqual(catalog.failures, [])
  assert.equal(catalog.complete, true)
  assert.equal(catalog.effect_scope, 'next_message')
  assert.equal(normalizeModelCatalog(undefined).default_selection, null)
  assert.equal(normalizeModelCatalog({ providers: 'x', default: [] }).groups.length, 0)
  assert.equal(normalizeModelCatalog({ default: { fake: 7 } }).default_selection, null)
  assert.equal(normalizeModelCatalog({ default: { '': 'm' } }).default_selection, null)
})

test('normalizes permission payloads into display-safe approval items', () => {
  const item = approvalFromPermission({
    id: 'per_1',
    sessionID: 's1',
    permission: 'bash',
    patterns: ['echo hello', 'cat x'],
    metadata: { command: 'secret raw args' },
    tool: { messageID: 'm', callID: 'call_1' },
  }, { now: () => 1000 })
  assert.deepEqual(item, {
    approval_id: 'per_1',
    session_id: 's1',
    tool_name: 'bash',
    call_id: 'call_1',
    reason: 'echo hello, cat x',
    expires_at_unix_ms: 1000 + 24 * 60 * 60 * 1000,
  })
  const fallback = approvalFromPermission({ id: 'p', sessionID: 's', patterns: 'echo *', metadata: { command: 'run' } }, { now: () => 0 })
  assert.equal(fallback.reason, 'echo *')
  const command = approvalFromPermission({ id: 'p', sessionID: 's', metadata: { command: 'git   status\n --short' } }, { now: () => 0 })
  assert.equal(command.reason, 'git status --short')
  const empty = approvalFromPermission({ id: 'p', sessionID: 's' }, { now: () => 0 })
  assert.equal(empty.reason, 'Approval requested')
  assert.equal(empty.tool_name, 'permission')
  assert.equal(empty.call_id, '')
  assert.equal(approvalFromPermission(null), null)
  assert.equal(approvalFromPermission({ id: '', sessionID: 's' }), null)
  assert.equal(approvalFromPermission({ id: 'p' }), null)
  assert.equal(approvalFromPermission({ id: 'p', sessionID: 's', permission: 7 }).tool_name, 'permission')
})

test('bounds and sanitizes display strings', () => {
  assert.equal(displayText('  a\tb\nc  '), 'a b c')
  assert.equal(displayText('abcdef', 3), 'abc')
  assert.equal(displayText(7), '')
  assert.equal(sanitizeName('C:\\tmp\\a\\file.txt'), 'file.txt')
  assert.equal(sanitizeName('/x/y/'), 'y')
  assert.equal(sanitizeName('/x/y/'), 'y')
  assert.equal(sanitizeName('', 'fallback'), 'fallback')
  assert.equal(sanitizeName(undefined, 'fallback'), 'fallback')
  assert.equal(sanitizeName('a'.repeat(400)).length, 256)
})
