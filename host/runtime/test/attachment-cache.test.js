// Attachment object cache, single-flight and session fence behaviour.
//
// The cache is memory only and device-scoped because one Access object is
// bound to exactly one device. Every hit is re-verified through the relay
// client before it is served; a dead object is deleted and re-materialized.
import test from 'node:test'
import assert from 'node:assert/strict'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { AttachmentService } from '../src/attachments/service.js'
import { StateStore } from '../src/state/store.js'
import { AttachmentTestSource } from './support/attachment-source.js'
import { fakeAttachmentRelay } from './support/attachment-relay.js'

const TTL = 12 * 60 * 60 * 1000
const MARGIN = 5 * 60 * 1000

function makeService({
  relay = fakeAttachmentRelay(),
  ttlMs = TTL,
  objectCacheLimit = 1024,
  sessions = [{ sessionId: 's1', running: false }, { sessionId: 's2', running: false }],
  store = null,
} = {}) {
  let now = 1_000
  const adapter = new AttachmentTestSource({
    now: () => now,
    sessions,
    policy: {
      max_total_bytes: 64,
      max_chunk_bytes: 4,
      max_concurrent: 4,
      idle_timeout_ms: 30_000,
      overall_timeout_ms: 120_000,
    },
  })
  const channels = new Map([
    ['channel-1', { deviceId: 'device-1', channelId: 'channel-1' }],
    ['channel-2', { deviceId: 'device-2', channelId: 'channel-2' }],
  ])
  const logs = []
  const revoked = new Set()
  const record = (level) => (event, fields = {}) => logs.push({ level, event, ...fields })
  const service = new AttachmentService({
    hostId: 'host-1',
    adapter,
    security: {
      getChannel: (id) => channels.get(id) ?? null,
      getChannelReceive: () => ({ budget: { envelope_bytes: 16 * 1024 * 1024 } }),
    },
    store: store ?? { isRevoked: (deviceId) => revoked.has(deviceId) },
    logger: { info: record('info'), warn: record('warn'), error: record('error'), debug: record('debug') },
    now: () => now,
    timers: false,
    relay,
    spoolDir: mkdtempSync(join(tmpdir(), 'whalerein-spool-')),
    ttlMs,
    objectCacheLimit,
  })
  return {
    service,
    adapter,
    relay,
    logs,
    revoked,
    advance: (ms) => { now += ms },
  }
}

function args(overrides = {}) {
  return {
    request: { request_id: 'request-1', trace_id: 'trace-1', host_id: 'host-1' },
    deviceId: 'device-1',
    channelId: 'channel-1',
    sessionId: 's1',
    attachmentRef: 'a1',
    ...overrides,
  }
}

test('a cache hit returns fresh metadata without opening, spooling or reserving', async () => {
  const { service, adapter, relay } = makeService()
  adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij'), name: 'note.bin' })
  const first = await service.open(args())
  const second = await service.open(args())
  assert.equal(adapter.opens, 1, 'the native attachment is opened once')
  assert.equal(adapter.nativeReads, 3, 'the native bytes are read once')
  assert.equal(relay.calls.length, 1, 'the object is reserved and uploaded once')
  assert.equal(relay.verifies.length, 1, 'the hit is re-verified through Access')
  assert.equal(relay.verifies[0].objectId, first.object.object.object_id)
  assert.equal(relay.verifies[0].deviceId, 'device-1')
  assert.equal(second.attachment_ref, 'a1')
  assert.equal(second.size, first.size)
  assert.equal(second.media_type, first.media_type)
  assert.equal(second.name, first.name)
  assert.deepEqual(second.object.object, first.object.object)
  assert.deepEqual(second.object.key, first.object.key)
  assert.notEqual(second.object.key, first.object.key, 'metadata ownership is not shared')
  assert.equal(service.describe().cached, 1)
})

test('another device never reuses the first device object', async () => {
  const { service, adapter, relay } = makeService()
  adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  const first = await service.open(args())
  const second = await service.open(args({ deviceId: 'device-2', channelId: 'channel-2' }))
  assert.equal(adapter.opens, 2)
  assert.equal(relay.calls.length, 2)
  assert.notEqual(second.object.object.object_id, first.object.object.object_id)
  // The first device still owns a usable cache entry.
  const again = await service.open(args())
  assert.equal(adapter.opens, 2)
  assert.equal(again.object.object.object_id, first.object.object.object_id)
})

test('an expired or near-expiry entry is re-materialized instead of served', async () => {
  const ttlMs = 6 * 60 * 1000
  const { service, adapter, relay, advance } = makeService({ ttlMs })
  adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  const first = await service.open(args())
  assert.equal(adapter.opens, 1)

  // Inside the usable window the hit is served.
  advance(ttlMs - MARGIN - 1)
  const cached = await service.open(args())
  assert.equal(adapter.opens, 1)
  assert.equal(cached.object.object.object_id, first.object.object.object_id)

  // Crossing the safety margin re-materializes even though the Access TTL has
  // not elapsed.
  advance(2)
  const fresh = await service.open(args())
  assert.equal(adapter.opens, 2)
  assert.equal(relay.calls.length, 2)
  assert.notEqual(fresh.object.object.object_id, first.object.object.object_id)
})

test('a verify 404 self-heals with delete and a fresh upload', async () => {
  const relay = fakeAttachmentRelay()
  relay.verifyOutcome = (() => {
    let calls = 0
    return () => (calls++ === 0 ? 'missing' : 'found')
  })()
  const { service, adapter } = makeService({ relay })
  adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  const first = await service.open(args())
  assert.equal(adapter.opens, 1)

  const healed = await service.open(args())
  assert.equal(relay.deleted.length, 1)
  assert.equal(relay.deleted[0], first.object.object.object_id)
  assert.equal(adapter.opens, 2)
  assert.equal(relay.calls.length, 2)
  assert.notEqual(healed.object.object.object_id, first.object.object.object_id)

  // The healed object is served from cache on the next open.
  const cached = await service.open(args())
  assert.equal(adapter.opens, 2)
  assert.equal(cached.object.object.object_id, healed.object.object.object_id)
})

test('a verify 409 is a definitive death too', async () => {
  const relay = fakeAttachmentRelay()
  relay.verifyOutcome = 'mismatch'
  const { service, adapter } = makeService({ relay })
  adapter.attach({ ref: 'a1', bytes: Buffer.from('abc') })
  const first = await service.open(args())
  const healed = await service.open(args())
  assert.equal(relay.deleted[0], first.object.object.object_id)
  assert.equal(adapter.opens, 2)
  assert.notEqual(healed.object.object.object_id, first.object.object.object_id)
})

test('a verify transport failure fails closed but preserves the entry', async () => {
  const relay = fakeAttachmentRelay()
  const { service, adapter } = makeService({ relay })
  adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  const first = await service.open(args())
  relay.verifyOutcome = new Error('access down')
  await assert.rejects(service.open(args()), (error) => error.code === 'unavailable')
  assert.equal(adapter.opens, 1, 'the stale object is never re-materialized on a transient failure')
  assert.equal(service.describe().cached, 1, 'the entry survives a transient verify failure')
  // A later successful verify serves the same object without a re-upload.
  relay.verifyOutcome = 'found'
  const again = await service.open(args())
  assert.equal(adapter.opens, 1)
  assert.equal(again.object.object.object_id, first.object.object.object_id)
})

test('a deleted session is rejected before a warmed cache entry is served', async () => {
  const { service, adapter, relay } = makeService()
  adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  const first = await service.open(args())
  assert.equal(service.describe().cached, 1)

  adapter.sessions.delete('s1')
  await assert.rejects(service.open(args()), (error) => error.code === 'not_found')
  assert.equal(adapter.opens, 1, 'the cache is not served without a visible session')
  assert.equal(relay.verifies.length, 0, 'session visibility is checked before the cache verify')

  // Restoring visibility makes the same warmed entry servable again.
  adapter.sessions.set('s1', { sessionId: 's1', running: false, agentAvailable: true })
  const again = await service.open(args())
  assert.equal(adapter.opens, 1)
  assert.equal(again.object.object.object_id, first.object.object.object_id)
})

test('concurrent opens of one occurrence share one native open and one upload', async () => {
  const { service, adapter, relay } = makeService()
  adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  adapter.readDelayMs = 20
  const [first, second] = await Promise.all([service.open(args()), service.open(args())])
  assert.equal(adapter.opens, 1)
  assert.equal(relay.calls.length, 1)
  assert.equal(first.object.object.object_id, second.object.object.object_id)
  assert.equal(service.describe().cached, 1)
})

test('a failed upload leaves no cache entry for the occurrence', async () => {
  const relay = fakeAttachmentRelay({ failWith: 'unavailable' })
  const { service, adapter } = makeService({ relay })
  adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  await assert.rejects(service.open(args()), (error) => error.code === 'unavailable')
  assert.equal(service.describe().cached, 0)
  relay.failWith = null
  const retried = await service.open(args())
  assert.equal(adapter.opens, 2)
  assert.equal(retried.object.object.object_id, relay.objects[0].object.object_id)
})

test('device revocation fences only that device scopes and evicts its entries', async () => {
  const { service, adapter, relay } = makeService()
  adapter.attach({ ref: 'a1', bytes: Buffer.from('device-one') })
  adapter.attach({ sessionId: 's2', ref: 'a2', bytes: Buffer.from('device-two') })
  const one = await service.open(args())
  const two = await service.open(args({ deviceId: 'device-2', channelId: 'channel-2', sessionId: 's2', attachmentRef: 'a2' }))
  assert.equal(service.describe().cached, 2)

  assert.equal(service.revokeDevice('device-1'), 0)
  await service.flushFences()
  assert.deepEqual(relay.fences, ['s1'])
  assert.equal(service.describe().cached, 1, 'only the revoked device entry is evicted')

  // Device two is untouched: its next open is a hit.
  const twoAgain = await service.open(args({ deviceId: 'device-2', channelId: 'channel-2', sessionId: 's2', attachmentRef: 'a2' }))
  assert.equal(twoAgain.object.object.object_id, two.object.object.object_id)
  assert.equal(adapter.opens, 2)

  // Device one re-materializes because its entry is gone.
  const oneAgain = await service.open(args())
  assert.equal(adapter.opens, 3)
  assert.equal(relay.calls.length, 3)
  assert.notEqual(oneAgain.object.object.object_id, one.object.object.object_id)
})

test('revoking one of two devices in a shared conversation evicts only that device without fencing', async () => {
  const { service, adapter, relay, revoked } = makeService()
  adapter.attach({ ref: 'a1', bytes: Buffer.from('device-one') })
  adapter.attach({ ref: 'a2', bytes: Buffer.from('device-two') })
  const one = await service.open(args())
  const two = await service.open(args({ deviceId: 'device-2', channelId: 'channel-2', attachmentRef: 'a2' }))
  assert.equal(service.describe().cached, 2)
  assert.deepEqual(relay.fences, [])

  revoked.add('device-1')
  assert.equal(service.revokeDevice('device-1'), 0)
  await service.flushFences()
  assert.deepEqual(relay.fences, [], 'the shared conversation scope is not fenced')
  assert.equal(service.describe().cached, 1, 'only the revoked device entry is evicted')
  await assert.rejects(service.open(args()), (error) => error.code === 'forbidden')

  // Device two keeps its object: a cache hit without a new upload or reserve.
  const reserves = relay.calls.length
  const twoAgain = await service.open(args({ deviceId: 'device-2', channelId: 'channel-2', attachmentRef: 'a2' }))
  assert.equal(relay.calls.length, reserves)
  assert.equal(twoAgain.object.object.object_id, two.object.object.object_id)
})

test('revoking the only device in a conversation fences that scope', async () => {
  const { service, adapter, relay } = makeService()
  adapter.attach({ ref: 'a1', bytes: Buffer.from('sole-device') })
  await service.open(args())
  assert.equal(service.revokeDevice('device-1'), 0)
  await service.flushFences()
  assert.deepEqual(relay.fences, ['s1'])
  assert.equal(service.describe().cached, 0)
})

test('revokeScope deletes persisted scope rows for every device', async () => {
  const store = new StateStore({ path: ':memory:' })
  try {
    const { service, adapter, relay } = makeService({ store })
    adapter.attach({ ref: 'a1', bytes: Buffer.from('one') })
    adapter.attach({ ref: 'a2', bytes: Buffer.from('two') })
    await service.open(args())
    await service.open(args({ deviceId: 'device-2', channelId: 'channel-2', attachmentRef: 'a2' }))
    assert.deepEqual(store.attachmentScopesForScope('s1').sort(), ['device-1', 'device-2'])
    assert.equal(await service.revokeScope('s1'), 2)
    assert.deepEqual(relay.fences, ['s1'])
    assert.deepEqual(store.attachmentScopesForScope('s1'), [])
    assert.deepEqual(store.attachmentScopesForDevice('device-1'), [])
  } finally {
    store.close()
  }
})

test('a failed revokeScope fence keeps the scope rows for a later retry', async () => {
  const store = new StateStore({ path: ':memory:' })
  try {
    const { service, adapter, relay } = makeService({ store })
    adapter.attach({ ref: 'a1', bytes: Buffer.from('retry-fence') })
    await service.open(args())
    assert.deepEqual(store.attachmentScopesForScope('s1'), ['device-1'])

    relay.failFence = true
    assert.equal(await service.revokeScope('s1'), 1)
    assert.deepEqual(relay.fences, ['s1'])
    assert.deepEqual(store.attachmentScopesForScope('s1'), ['device-1'],
      'a failed fence keeps the durable evidence')

    relay.failFence = false
    assert.equal(await service.revokeScope('s1'), 0)
    assert.deepEqual(relay.fences, ['s1', 's1'])
    assert.deepEqual(store.attachmentScopesForScope('s1'), [])
  } finally {
    store.close()
  }
})

test('revokeScope deletes the Access objects before fencing', async () => {
  const { service, adapter, relay } = makeService()
  adapter.attach({ ref: 'a1', bytes: Buffer.from('delete-on-revoke') })
  const first = await service.open(args())
  await service.revokeScope('s1')
  assert.deepEqual(relay.deleted, [first.object.object.object_id])
})

test('a scope recorded before restart is fenced by revokeDevice after restart', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'whalerein-scope-store-'))
  const path = join(dir, 'state.sqlite')
  try {
    const firstStore = new StateStore({ path })
    const first = makeService({ store: firstStore })
    first.adapter.attach({ ref: 'a1', bytes: Buffer.from('before-restart') })
    await first.service.open(args())
    assert.deepEqual(firstStore.attachmentScopesForDevice('device-1'), ['s1'])
    firstStore.close()

    // A new process has no in-memory scope set, only the durable index.
    const secondStore = new StateStore({ path })
    try {
      const second = makeService({ store: secondStore })
      second.service.revokeDevice('device-1')
      await second.service.flushFences()
      assert.deepEqual(second.relay.fences, ['s1'])
      assert.deepEqual(secondStore.attachmentScopesForDevice('device-1'), [])
    } finally {
      secondStore.close()
    }
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
})

test('revokeScope fences one conversation and evicts every device entry in it', async () => {
  const { service, adapter, relay } = makeService()
  adapter.attach({ ref: 'a1', bytes: Buffer.from('one') })
  adapter.attach({ ref: 'a2', bytes: Buffer.from('two') })
  await service.open(args())
  await service.open(args({ deviceId: 'device-2', channelId: 'channel-2', attachmentRef: 'a2' }))
  assert.equal(service.describe().cached, 2)

  assert.equal(await service.revokeScope('s1'), 2)
  assert.deepEqual(relay.fences, ['s1'])
  assert.equal(service.describe().cached, 0)
  assert.equal(await service.revokeScope(''), 0)
  assert.deepEqual(relay.fences, ['s1'])
})

test('the object cache is bounded and refreshes LRU order on a hit', async () => {
  const { service, adapter } = makeService({ objectCacheLimit: 2 })
  for (const ref of ['a1', 'a2', 'a3']) adapter.attach({ ref, bytes: Buffer.from(ref) })
  await service.open(args({ attachmentRef: 'a1' }))
  await service.open(args({ attachmentRef: 'a2' }))
  // Touch a1 so a2 becomes the least recently used entry.
  await service.open(args({ attachmentRef: 'a1' }))
  assert.equal(service.describe().cached, 2)
  // a3 evicts a2, not the recently used a1.
  await service.open(args({ attachmentRef: 'a3' }))
  assert.equal(service.describe().cached, 2)
  const a1 = await service.open(args({ attachmentRef: 'a1' }))
  assert.equal(a1.object.object.object_id, 'a'.repeat(31) + '1')
  const a2 = await service.open(args({ attachmentRef: 'a2' }))
  assert.notEqual(a2.object.object.object_id, 'a'.repeat(31) + '2')
})