import assert from 'node:assert/strict'
import test from 'node:test'

import { DSH_PRODUCT, DSH_PROJECTION, DSH_WATCH_METHODS } from '../src/product.js'

test('the product spec describes the RFC v1 DSH server', () => {
  assert.equal(DSH_PRODUCT.product, 'dsh')
  assert.equal(DSH_PRODUCT.displayName, 'DSH')
  assert.equal(DSH_PRODUCT.projection, DSH_PROJECTION)
  assert.equal(DSH_PROJECTION, 'whalerein/app-server/v1')
  assert.equal(DSH_PRODUCT.serverVersion, '0.1.0')
  assert.equal(DSH_PRODUCT.runDirName, 'dsh')
  assert.deepEqual([...DSH_PRODUCT.runDirEnvs], ['WHALEREIN_APP_SERVER_RUN_DIR', 'DSH_APP_SERVER_RUN_DIR'])
  assert.deepEqual(DSH_PRODUCT.legacyRunDirs.darwin, ['~/.dsh-as'])
  assert.deepEqual(DSH_PRODUCT.legacyRunDirs.linux, ['${XDG_RUNTIME_DIR:-$HOME/.cache}/dsh-as'])
  assert.deepEqual(DSH_PRODUCT.legacyRunDirs.win32, ['%LOCALAPPDATA%\\dsh-app-server\\run'])
  assert.ok(DSH_PRODUCT.knownMethods.includes('session.message_reply'))
  assert.ok(DSH_PRODUCT.fencedMethods.includes('question.answer'))
  assert.deepEqual([...DSH_PRODUCT.dedupedMethods], ['session.send'])
  assert.ok(DSH_PRODUCT.bulkMethods.includes('session.send'))
  assert.equal(DSH_PRODUCT.pipeBase, '\\\\.\\pipe\\dsh-app-server-')
  assert.match(DSH_PRODUCT.pipeExecutable({ arch: 'x64' }), /bin\/win32-x64\/dsh-app-server-pipe\.exe$/)
})

test('watch channel descriptors expose the DSH notification methods and gap params', () => {
  assert.deepEqual(DSH_PRODUCT.watchChannels.map(channel => channel.eventMethod), [...DSH_WATCH_METHODS])
  const channel = DSH_PRODUCT.watchChannels[0]
  assert.equal(channel.gapMethod, 'session.gap')
  assert.equal(channel.channelOf({ watch_id: 'watch-1' }), 'watch-1')
  assert.equal(channel.sessionOf({ session_id: 'session-1' }), 'session-1')
  // latest_seq comes from the explicit field, a plain seq, or a history cursor.
  assert.equal(channel.seqOf({ latest_seq: 3 }), 3)
  assert.equal(channel.seqOf({ seq: 4 }), 4)
  assert.equal(channel.seqOf({ cursor: 'seq:12' }), 12)
  assert.equal(channel.seqOf({}), undefined)
  assert.deepEqual(
    channel.gapParams({ channel: 'watch-1', session: 'session-1', latestSeq: 5, reason: 'overflow' }),
    { watch_id: 'watch-1', session_id: 'session-1', reason: 'overflow', latest_seq: 5 },
  )
  assert.deepEqual(
    channel.gapParams({ channel: 'watch-1', session: 'session-1', reason: 'overflow' }),
    { watch_id: 'watch-1', session_id: 'session-1', reason: 'overflow' },
  )
})
