import assert from 'node:assert/strict'
import { test } from 'node:test'

import {
  approvalFromPermission, attachmentContent, blockFromPart, displayText, isSessionRunning,
  normalizeMessage, normalizeModelCatalog, normalizeSessionSummary, sanitizeName, toolActivity,
} from '../src/normalize.js'

test('sanitizes display text, filenames and attachment metadata', () => {
  assert.equal(displayText('  hello\x00\tworld  ', 8), 'hello wo')
  assert.equal(sanitizeName('/a/b/file.txt', 'fallback'), 'file.txt')
  assert.equal(sanitizeName('///', 'fallback'), 'fallback')
  assert.deepEqual(attachmentContent({ mime: 'image/png', filename: '/tmp/pic.png', size: 42 }), {
    media_type: 'image/png',
    name: 'pic.png',
    size: 42,
    available: false,
    native: null,
  })
  assert.equal(attachmentContent({ mime: 'invalid' }).media_type, 'application/octet-stream')
})

test('normalizes OpenCode v2 user, assistant, shell, compaction, and plumbing messages', () => {
  const user = normalizeMessage({
    id: 'm_u1',
    type: 'user',
    text: 'hello',
    files: [{ mime: 'text/plain', filename: 'a.txt' }],
    time: { created: 100 },
  })
  assert.equal(user.role, 'user')
  assert.equal(user.text, 'hello')
  assert.equal(user.delivery_id, 'm_u1')
  assert.equal(user.blocks.length, 2)

  const assistant = normalizeMessage({
    id: 'm_a1',
    type: 'assistant',
    agent: 'build',
    model: { providerID: 'opencode', id: 'big-pickle' },
    time: { created: 200, completed: 250 },
    retry: { attempt: 1 },
    content: [
      { type: 'reasoning', text: 'thinking' },
      { type: 'text', text: 'answer' },
      {
        type: 'tool',
        id: 't1',
        name: 'bash',
        state: {
          status: 'completed',
          input: { command: 'ls' },
          metadata: { title: 'List files' },
          content: [{ type: 'text', text: 'README.md' }, { type: 'file', mime: 'image/png', filename: 'out.png' }],
        },
        time: { created: 210, completed: 220 },
      },
      {
        type: 'tool',
        id: 't2',
        name: 'read',
        state: { status: 'error', input: {}, error: { type: 'io', message: 'ENOENT' } },
        time: { created: 225 },
      },
      { type: 'tool', id: 't3', name: 'edit', state: { status: 'running', input: {}, metadata: {} }, time: { created: 230 } },
      { type: 'tool', id: 't4', name: 'grep', state: { status: 'streaming', input: '' }, time: { created: 235 } },
    ],
  })
  assert.equal(assistant.role, 'assistant')
  assert.equal(assistant.text, 'answer')
  assert.equal(assistant.origin_attempt, 'm_a1')
  assert.equal(assistant.blocks[0].type, 'reasoning')
  assert.equal(assistant.blocks[2].outcome, 'succeeded')
  assert.equal(assistant.blocks[2].summary, 'List files')
  assert.equal(assistant.blocks[2].result.length, 2)
  assert.equal(assistant.blocks[3].outcome, 'failed')
  assert.deepEqual(assistant.blocks[3].result, [{ type: 'text', text: 'ENOENT' }])
  assert.deepEqual(assistant.blocks[4].stages, ['preparation', 'execution'])
  assert.deepEqual(assistant.blocks[5].stages, ['preparation'])
  assert.equal(assistant.blocks[6].category, 'retry')

  const shellOk = normalizeMessage({
    id: 'm_sh1', type: 'shell', shellID: 'sh_1', command: 'echo ok', status: 'exited', exit: 0,
    output: { output: 'ok', cursor: 2, size: 2, truncated: false }, time: { created: 300 },
  })
  assert.equal(shellOk.blocks[0].outcome, 'succeeded')

  const shellFail = normalizeMessage({
    id: 'm_sh2', type: 'shell', shellID: 'sh_2', command: 'false', status: 'exited', exit: 1,
    output: { output: 'err', cursor: 3, size: 3, truncated: false }, time: { created: 301 },
  })
  assert.equal(shellFail.blocks[0].outcome, 'failed')

  const compaction = normalizeMessage({ id: 'm_c1', type: 'compaction', status: 'completed', time: { created: 400 } })
  assert.equal(compaction.blocks[0].category, 'compaction')

  // Internal v2 plumbing types are dropped cleanly.
  for (const plumbing of ['agent-switched', 'model-switched', 'location-switched', 'synthetic', 'system', 'skill', 'idle']) {
    assert.equal(normalizeMessage({ id: `m_${plumbing}`, type: plumbing, time: { created: 500 } }), null)
  }

  const unknown = normalizeMessage({ id: 'm_unk', type: 'future-type', time: { created: 600 } })
  assert.equal(unknown.blocks[0].category, 'unsupported_content')
  assert.equal(normalizeMessage(null), null)
  assert.equal(blockFromPart(null), null)
  assert.equal(toolActivity({ id: 'x', name: '', state: {} }).name, 'tool')
})

test('normalizes session summaries, running heuristic, model catalog, and permissions', () => {
  assert.equal(isSessionRunning({ time: { created: 1, updated: 1 } }), false)
  assert.equal(isSessionRunning({ time: { created: 1, updated: 2, busy: 10 } }), true)
  assert.equal(isSessionRunning({ time: { created: 1, updated: 2, busy: 10, idle: 12 } }), false)
  assert.equal(isSessionRunning({ time: { created: 1, updated: 2, busy: 15, idle: 12 } }), true)

  const summary = normalizeSessionSummary(
    { id: 's1', title: 'Demo', time: { created: 1, updated: 9, archived: 10 }, location: { directory: '/work/app' } },
    { running: true, needsConfirmation: true },
  )
  assert.deepEqual(summary, {
    session_id: 's1',
    title: 'Demo',
    cwd: '/work/app',
    updated_at_unix_ms: 9,
    running: true,
    queued_prompts: 0,
    archived: true,
    needs_confirmation: true,
  })

  const catalog = normalizeModelCatalog({
    models: [
      { id: 'm1', providerID: 'p1', name: 'Model One' },
      { id: 'm1', providerID: 'p1', name: 'Duplicate' },
    ],
    providers: [{ id: 'p1', name: 'Provider One' }],
    defaultModel: { providerID: 'p1', id: 'm1' },
  })
  assert.equal(catalog.groups.length, 1)
  assert.equal(catalog.groups[0].name, 'Provider One')
  assert.equal(catalog.groups[0].models.length, 1)
  assert.deepEqual(catalog.default_selection, { provider: 'p1', model: 'm1' })

  const approval = approvalFromPermission({
    id: 'perm_1',
    sessionID: 's1',
    action: 'bash',
    resources: ['rm -rf /tmp/x'],
    message: 'Run shell command',
    source: { type: 'tool', messageID: 'm1', id: 'call_1' },
  }, { now: () => 1000, expiresInMs: 500 })
  assert.deepEqual(approval, {
    approval_id: 'perm_1',
    session_id: 's1',
    tool_name: 'bash',
    call_id: 'call_1',
    reason: 'Run shell command',
    expires_at_unix_ms: 1500,
  })
  assert.equal(approvalFromPermission({ id: '', sessionID: 's1' }), null)
})
