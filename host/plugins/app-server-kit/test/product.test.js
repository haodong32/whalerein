import assert from 'node:assert/strict'
import { test } from 'node:test'

import {
  ERROR,
  FENCED_METHODS,
  defineProduct,
  isProductSpec,
  toProduct,
} from '../index.js'

const BASE = {
  product: 'test',
  displayName: 'Test',
  projection: 'whalerein/app-server/v1',
  serverVersion: '0.1.0',
}

test('applies safe defaults and freezes the normalized spec', () => {
  const product = defineProduct(BASE)
  assert.equal(Object.isFrozen(product), true)
  assert.equal(product.protocolVersion, 1)
  assert.equal(product.runDirName, 'test')
  assert.deepEqual(product.runDirEnvs, [])
  assert.deepEqual(product.legacyRunDirs, {})
  assert.equal(product.profileId, undefined)
  assert.deepEqual(product.knownMethods, [])
  assert.deepEqual(product.dedupedMethods, [])
  assert.deepEqual(product.bulkMethods, [])
  assert.equal(product.watchChannel, null)
  assert.deepEqual(product.watchChannels, [])
  assert.equal(product.activityChannel, null)
  assert.deepEqual(product.errorExtensions, {})
  assert.equal(product.errors.INVALID_PARAMS, ERROR.INVALID_PARAMS)
  assert.equal(product.pipeBase, '\\\\.\\pipe\\app-server-')
  assert.equal(product.pipeExecutable, undefined)
  // Generic write methods are always fenced; products extend the set.
  for (const method of FENCED_METHODS) assert.ok(product.fencedMethods.includes(method))
  assert.equal(isProductSpec(product), true)
  assert.equal(defineProduct(product), product)
  assert.equal(toProduct(product), product)
})

test('rejects invalid or unsupported specifications', () => {
  assert.throws(() => defineProduct(), TypeError)
  assert.throws(() => defineProduct([]), TypeError)
  assert.throws(() => defineProduct({}), TypeError)
  assert.throws(() => defineProduct({ ...BASE, product: '' }), /product/)
  assert.throws(() => defineProduct({ ...BASE, displayName: undefined }), /displayName/)
  assert.throws(() => defineProduct({ ...BASE, projection: '' }), /projection/)
  assert.throws(() => defineProduct({ ...BASE, serverVersion: 'next' }), /semantic version/)
  assert.throws(() => defineProduct({ ...BASE, unknownField: true }), /unsupported field/)
  assert.throws(() => defineProduct({ ...BASE, runDirName: '../escape' }), /single safe path segment/)
  assert.throws(() => defineProduct({ ...BASE, runDirEnvs: ['bad-name'] }), /environment variable/)
  assert.throws(() => defineProduct({ ...BASE, legacyRunDirs: [] }), /object keyed by platform/)
  assert.throws(() => defineProduct({ ...BASE, legacyRunDirs: { beos: [] } }), /unsupported platform/)
  assert.throws(() => defineProduct({ ...BASE, profileId: 'nope' }), /profileId/)
  assert.throws(() => defineProduct({ ...BASE, profileId: { validate: 42 } }), /profileId.validate/)
  assert.throws(() => defineProduct({ ...BASE, knownMethods: 'session.list' }), /knownMethods/)
  assert.throws(() => defineProduct({ ...BASE, fencedMethods: [1] }), /fencedMethods/)
  assert.throws(() => defineProduct({ ...BASE, errorExtensions: { lower: -1 } }), /error extension name/)
  assert.throws(() => defineProduct({ ...BASE, errorExtensions: { BAD: 1 } }), /negative integer/)
  assert.throws(() => defineProduct({ ...BASE, errorExtensions: { INVALID_PARAMS: -32099 } }), /protocol code table/)
  assert.throws(() => defineProduct({ ...BASE, watchChannel: 'session.event' }), /watchChannel/)
  assert.throws(() => defineProduct({ ...BASE, watchChannel: { eventMethod: 'x', bogus: 1 } }), /unsupported field/)
  assert.throws(() => defineProduct({ ...BASE, watchChannel: { eventMethod: 'x', queuedLimit: 0 } }), /queuedLimit/)
  assert.throws(() => defineProduct({ ...BASE, watchChannel: { eventMethod: 'x' }, watchChannels: [] }), /either watchChannel or watchChannels/)
  assert.throws(() => defineProduct({ ...BASE, activityChannel: { bogus: true } }), /unsupported field/)
  assert.throws(() => defineProduct({ ...BASE, pipeExecutable: 42 }), /pipeExecutable/)
})

test('normalizes method sets, error extensions, profile identity and channels', () => {
  const capture = () => undefined
  const product = defineProduct({
    ...BASE,
    knownMethods: ['session.list', 'session.list', 'session.state'],
    fencedMethods: ['session.list', 'session.send'],
    dedupedMethods: ['session.send'],
    bulkMethods: ['session.send'],
    errorExtensions: { CREATE_THING_NOT_FOUND: -32018 },
    profileId: { file: 'state/id', validate: '^[a-z]+$', fallbackToHash: false },
    pipeBase: '\\\\.\\pipe\\other-',
    pipeExecutable: capture,
    watchChannel: [
      {
        eventMethod: 'session.event',
        channelOf: params => params.watch_id,
        queuedLimit: 12,
      },
      {
        eventMethod: 'history.batch',
        gapMethod: 'history.gap',
        eventSeq: () => 3,
        trimSnapshot: snapshot => snapshot,
      },
    ],
    activityChannel: { method: 'session.activity' },
  })
  assert.deepEqual(product.knownMethods, ['session.list', 'session.state'])
  assert.ok(product.fencedMethods.includes('session.send'))
  assert.deepEqual(product.dedupedMethods, ['session.send'])
  assert.deepEqual(product.bulkMethods, ['session.send'])
  assert.equal(product.errors.CREATE_THING_NOT_FOUND, -32018)
  assert.equal(product.profileId.file, 'state/id')
  assert.equal(product.profileId.fallbackToHash, false)
  assert.ok(product.profileId.validate instanceof RegExp)
  assert.equal(product.pipeBase, '\\\\.\\pipe\\other-')
  assert.equal(product.pipeExecutable, capture)
  assert.equal(product.watchChannels.length, 2)
  assert.equal(product.watchChannel, product.watchChannels[0])
  assert.equal(product.watchChannel.eventMethod, 'session.event')
  assert.equal(product.watchChannel.gapMethod, 'session.gap')
  assert.equal(product.watchChannel.queuedLimit, 12)
  assert.deepEqual(product.watchChannel.gapParams({ channel: 'w', session: 's', latestSeq: 4, reason: 'overflow' }), {
    watch_id: 'w', session_id: 's', reason: 'overflow', latest_seq: 4,
  })
  assert.deepEqual(product.watchChannel.eventParams({ channel: 'w', session: 's', seq: 4, event: 'e' }), {
    watch_id: 'w', session_id: 's', seq: 4, event: 'e',
  })
  assert.equal(product.watchChannel.eventSeq('x'), undefined)
  assert.equal(product.watchChannel.snapshotSeq({ cursor: 7 }), 7)
  assert.equal(product.watchChannel.snapshotSeq({}), undefined)
  assert.deepEqual(product.watchChannel.trimSnapshot({ cursor: 1, records: [1], hasMore: false }), {
    cursor: 1, records: [], hasMore: true,
  })
  assert.equal(product.watchChannels[1].eventSeq({ seq: 9 }), 3)
  assert.equal(product.activityChannel.method, 'session.activity')
  assert.deepEqual(product.activityChannel.channelOf({ watch_id: 'w' }), 'w')
})

test('accepts a derived profile identity and rejects ambiguous derive specs', () => {
  const derive = () => 'a'.repeat(32)
  const product = defineProduct({ ...BASE, profileId: { derive } })
  assert.equal(product.profileId.derive, derive)
  assert.equal(product.profileId.file, undefined)
  assert.equal(product.profileId.fallbackToHash, undefined)
  assert.equal(Object.isFrozen(product.profileId), true)

  assert.throws(() => defineProduct({ ...BASE, profileId: { derive: 'nope' } }), /profileId\.derive/)
  assert.throws(
    () => defineProduct({ ...BASE, profileId: { derive, file: 'state/id' } }),
    /either derive or file/,
  )
  assert.throws(
    () => defineProduct({ ...BASE, profileId: { derive, validate: /^[a-f0-9]+$/ } }),
    /either derive or validate/,
  )
})
