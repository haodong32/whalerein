import assert from 'node:assert/strict'
import { readFile } from 'node:fs/promises'
import { test } from 'node:test'

import { OPENCODE_PRODUCT, deriveProfileId } from '../src/product.js'
import {
  BULK_METHODS, DEDUPED_METHODS, FEATURES, IMPLEMENTED_METHODS, KNOWN_METHODS, MIN_OPENCODE_VERSION,
  PLUGIN_ID, PROTOCOL_PROJECTION, SERVER_VERSION, SOURCE_PROJECTION, WATCH_METHODS,
} from '../src/constants.js'

const manifest = JSON.parse(await readFile(new URL('../package.json', import.meta.url), 'utf8'))

test('declares the frozen OpenCode v2 product identity', () => {
  assert.equal(OPENCODE_PRODUCT.product, 'opencode')
  assert.equal(OPENCODE_PRODUCT.displayName, 'OpenCode')
  assert.equal(OPENCODE_PRODUCT.projection, 'whalerein/app-server/v1')
  assert.equal(OPENCODE_PRODUCT.projection, PROTOCOL_PROJECTION)
  assert.equal(OPENCODE_PRODUCT.serverVersion, SERVER_VERSION)
  assert.equal(OPENCODE_PRODUCT.runDirName, 'opencode')
  assert.deepEqual([...OPENCODE_PRODUCT.runDirEnvs], [])
  assert.deepEqual(OPENCODE_PRODUCT.legacyRunDirs, {})
  assert.equal(OPENCODE_PRODUCT.protocolVersion, 1)
  assert.equal(PLUGIN_ID, 'whalerein-opencode-app-server')
})

test('keeps package and protocol versions in sync', () => {
  assert.equal(SERVER_VERSION, manifest.version)
  assert.equal(MIN_OPENCODE_VERSION, '2.0.0')
  assert.equal(SOURCE_PROJECTION, 'whalerein/opencode/v1')
  assert.equal(manifest.name, '@whalerein/opencode-app-server')
  assert.equal(manifest.type, 'module')
  assert.deepEqual(manifest.dependencies, {})
  assert.equal(manifest.engines.node, '>=20')
  assert.equal(manifest.engines.opencode, '>=2.0.0')
})

test('derives a stable profile id from the canonical workspace path', () => {
  const first = deriveProfileId('/tmp/workspaces/app')
  assert.match(first, /^[a-f0-9]{64}$/)
  assert.equal(first, deriveProfileId('/tmp/workspaces/app'))
  assert.notEqual(first, deriveProfileId('/tmp/workspaces/other'))
  assert.notEqual(first, deriveProfileId('/tmp/workspaces'))
})

test('declares watch channels with per-method collapse metadata', () => {
  assert.equal(OPENCODE_PRODUCT.watchChannels.length, WATCH_METHODS.length)
  const history = OPENCODE_PRODUCT.watchChannels.find(channel => channel.eventMethod === 'history.batch')
  assert.equal(history.gapMethod, 'session.gap')
  assert.equal(history.channelOf({ watch_id: 'w1' }), 'w1')
  assert.equal(history.sessionOf({ session_id: 's1' }), 's1')
  assert.equal(history.seqOf({ latest_seq: 4 }), 4)
  assert.equal(history.seqOf({ seq: 5 }), 5)
  assert.equal(history.seqOf({ cursor: 'oc:7:3' }), 3)
  assert.equal(history.seqOf({ cursor: 'ocf:7:3' }), 3)
  assert.equal(history.seqOf({}), undefined)
  assert.deepEqual(history.gapParams({ channel: 'w1', session: 's1', reason: 'overflow', latestSeq: 9 }), {
    watch_id: 'w1', session_id: 's1', reason: 'overflow', latest_seq: 9,
  })
  assert.deepEqual(history.gapParams({ channel: 'w1', session: 's1', reason: 'overflow' }), {
    watch_id: 'w1', session_id: 's1', reason: 'overflow',
  })
  assert.equal(OPENCODE_PRODUCT.activityChannel.method, 'session.activity')
})

test('declares the method policy: implemented, known, deduped and bulk sets', () => {
  assert.ok(IMPLEMENTED_METHODS.includes('session.message_reply'))
  assert.ok(IMPLEMENTED_METHODS.includes('model.list'))
  assert.ok(IMPLEMENTED_METHODS.includes('approval.decide'))
  assert.ok(!IMPLEMENTED_METHODS.includes('session.fork'))
  assert.ok(!IMPLEMENTED_METHODS.includes('session.wait'))
  assert.ok(KNOWN_METHODS.includes('session.fork'))
  assert.ok(KNOWN_METHODS.includes('queue.read'))
  assert.ok(KNOWN_METHODS.includes('question.answer'))
  assert.ok(KNOWN_METHODS.includes('attachment.open'))
  for (const method of IMPLEMENTED_METHODS) assert.ok(KNOWN_METHODS.includes(method))
  assert.deepEqual([...DEDUPED_METHODS], ['session.send'])
  assert.ok(BULK_METHODS.includes('session.send'))
  assert.ok(OPENCODE_PRODUCT.dedupedMethods.includes('session.send'))
  assert.deepEqual(FEATURES, {
    live_text: true,
    live_reasoning: true,
    tool_activity: true,
    conversation_notices: true,
    attachments: false,
  })
})
