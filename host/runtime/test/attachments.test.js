import test from 'node:test'
import assert from 'node:assert/strict'
import { mkdtempSync, readdirSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { AttachmentService } from '../src/attachments/service.js'
import {
  effectiveChunkBytes,
  safeSuggestion,
  defaultAttachmentPolicy,
} from '../src/attachments/reader.js'
import { AttachmentTestSource } from './support/attachment-source.js'
import { CommandService } from '../src/commands/service.js'
import { StateStore } from '../src/state/store.js'
import { TestSource } from './support/source.js'
import { codec } from '../src/protocol.js'
import { startHarness } from './support/harness.js'
import { fakeAttachmentRelay } from './support/attachment-relay.js'

const proto = codec()

function makeService({
  adapterPolicy = {
    max_total_bytes: 64,
    max_chunk_bytes: 3,
    max_concurrent: 2,
    idle_timeout_ms: 30_000,
    overall_timeout_ms: 120_000,
  },
  policy = null,
  sessions = [{ sessionId: 's1', running: false }, { sessionId: 's2', running: false }],
  channels = true,
  receiveEnvelope = 16 * 1024 * 1024,
} = {}) {
  let now = 1000
  const adapter = new AttachmentTestSource({ now: () => now, sessions, policy: adapterPolicy })
  const channelMap = new Map([
    ['channel-1', { deviceId: 'device-1', channelId: 'channel-1' }],
    ['channel-2', { deviceId: 'device-2', channelId: 'channel-2' }],
  ])
  const revoked = new Set()
  const logs = []
  const record = (level) => (event, fields = {}) => logs.push({ level, event, ...fields })
  const security = {
    getChannel: (id) => (channels ? channelMap.get(id) ?? null : null),
    getChannelReceive: () => ({ budget: { envelope_bytes: receiveEnvelope } }),
  }
  const store = { isRevoked: (deviceId) => revoked.has(deviceId) }
  const relay = fakeAttachmentRelay()
  const spoolDir = mkdtempSync(join(tmpdir(), 'whalerein-spool-'))
  const service = new AttachmentService({
    hostId: 'host-1',
    adapter,
    security,
    store,
    logger: { info: record('info'), warn: record('warn'), error: record('error') },
    now: () => now,
    policy,
    envelopeBytes: 16 * 1024 * 1024,
    timers: false,
    relay,
    spoolDir,
    ttlMs: 12 * 60 * 60 * 1000,
  })
  return {
    service, adapter, logs, channelMap, revoked, relay, spoolDir,
    spoolEntries: () => readdirSync(spoolDir),
    advance: (ms) => { now += ms },
    now: () => now,
  }
}

function openRequest(overrides = {}) {
  return {
    request_id: 'request-1',
    trace_id: 'trace-1',
    host_id: 'host-1',
    ...overrides,
  }
}

function openArgs(overrides = {}) {
  return {
    request: openRequest(),
    deviceId: 'device-1',
    channelId: 'channel-1',
    sessionId: 's1',
    attachmentRef: 'a1',
    ...overrides,
  }
}

test('open streams one encrypted relay object and returns its metadata', async () => {
  const { service, adapter, relay, spoolEntries } = makeService()
  const bytes = Buffer.from('abcdefghij')
  adapter.attach({ ref: 'a1', bytes, name: '../secret/note.bin' })
  const opened = await service.open(openArgs())
  assert.equal(opened.session.host_id, 'host-1')
  assert.equal(opened.session.session_id, 's1')
  assert.equal(opened.attachment_ref, 'a1')
  assert.equal(opened.size, bytes.length)
  assert.equal(opened.name, 'note.bin')
  assert.equal(opened.policy.max_chunk_bytes, 3)
  assert.equal(opened.policy.max_total_bytes, 64)
  assert.equal(opened.expires_at_unix_ms, 1000 + 12 * 60 * 60 * 1000)
  assert.equal(opened.transfer_id, undefined)
  assert.equal(adapter.nativeReads, 4)
  // The object names ciphertext while the metadata keeps the plaintext proof.
  assert.equal(opened.object.object.owner_node_id, 'node-1')
  assert.match(opened.object.object.object_id, /^[a-f0-9]{32}$/)
  assert.equal(opened.object.object.purpose, 'PAYLOAD_PURPOSE_ATTACHMENT_PART')
  assert.equal(opened.object.object.ciphertext_bytes, relay.calls[0].bytes)
  assert.equal(opened.object.key.length, 32)
  assert.equal(opened.object.nonce.length, 7)
  assert.equal(opened.object.plaintext_sha256.length, 32)
  assert.equal(opened.object.plaintext_bytes, bytes.length)
  assert.equal(relay.calls.length, 1)
  assert.equal(relay.calls[0].purpose, 'PAYLOAD_PURPOSE_ATTACHMENT_PART')
  assert.equal(relay.calls[0].deviceId, 'device-1')
  assert.equal(relay.calls[0].channelId, 'channel-1')
  assert.equal(relay.calls[0].sessionId, 's1')
  assert.equal(service.activeTransfers, 0)
  assert.equal(service.describe().reservedBytes, 0)
  assert.equal(adapter.closeCalls.at(-1).cancel, false)
  assert.deepEqual(spoolEntries(), [], 'the encrypted spool is unlinked after upload')
})

test('an invalid source media type is normalized at the Host boundary', async () => {
  const { service, adapter } = makeService()
  adapter.attach({ ref: 'a1', bytes: Buffer.from('abc'), mediaType: 'text/plain; charset=utf-8' })
  assert.equal((await service.open(openArgs())).media_type, 'application/octet-stream')
  adapter.attach({ ref: 'a2', bytes: Buffer.from('abc'), mediaType: '' })
  assert.equal((await service.open(openArgs({ attachmentRef: 'a2' }))).media_type, 'application/octet-stream')
  adapter.attach({ ref: 'a3', bytes: Buffer.from('abc'), mediaType: 'application/vnd.acme+json' })
  assert.equal((await service.open(openArgs({ attachmentRef: 'a3' }))).media_type, 'application/vnd.acme+json')
})

test('missing membership and absent or corrupt native objects fail closed before any read', async () => {
  const { service, adapter } = makeService()
  adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  await assert.rejects(service.open(openArgs({ attachmentRef: 'missing' })), (error) => error.code === 'not_found')
  assert.equal(adapter.nativeReads, 0)
  adapter.attach({ ref: 'gone', bytes: Buffer.from('x'), missing: true })
  await assert.rejects(service.open(openArgs({ attachmentRef: 'gone' })), (error) => error.code === 'not_found')
  adapter.openFailure = 'payload_digest_mismatch'
  await assert.rejects(service.open(openArgs()), (error) => error.code === 'payload_digest_mismatch')
  assert.equal(adapter.nativeReads, 0)
  assert.equal(service.activeTransfers, 0)
})

test('foreign device, channel, host, session and occurrence fail closed', async () => {
  const { service, adapter, channelMap } = makeService()
  adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  await assert.rejects(service.open(openArgs({ deviceId: 'device-2' })), (error) => error.code === 'forbidden')
  await assert.rejects(service.open(openArgs({ channelId: 'channel-2' })), (error) => error.code === 'forbidden')
  await assert.rejects(
    service.open(openArgs({ request: openRequest({ host_id: 'host-2' }) })),
    (error) => error.code === 'forbidden',
  )
  await assert.rejects(service.open(openArgs({ sessionId: 's2' })), (error) => error.code === 'not_found')
  await assert.rejects(service.open(openArgs({ attachmentRef: 'a2' })), (error) => error.code === 'not_found')
  assert.equal(adapter.nativeReads, 0)
  assert.equal(service.activeTransfers, 0)
  channelMap.delete('channel-1')
  await assert.rejects(service.open(openArgs()), (error) => error.code === 'unauthorized')
})

test('open rejects oversize declarations before any native byte read', async () => {
  const { service, adapter } = makeService({ adapterPolicy: {
    max_total_bytes: 5, max_chunk_bytes: 3, max_concurrent: 2, idle_timeout_ms: 30_000, overall_timeout_ms: 120_000,
  } })
  adapter.attach({ ref: 'a1', bytes: Buffer.alloc(10) })
  await assert.rejects(service.open(openArgs()), (error) => error.code === 'payload_too_large')
  assert.equal(adapter.nativeReads, 0)
  assert.equal(adapter.closeCalls.length, 1)
  assert.equal(adapter.closeCalls[0].cancel, true)
  assert.equal(service.activeTransfers, 0)
  assert.equal(service.describe().reservedBytes, 0)
})

test('overall and idle expiry abort a slow spool and remove the temp file', async () => {
  const deadline = makeService({ policy: {
    max_total_bytes: 64, max_chunk_bytes: 3, max_concurrent: 2, idle_timeout_ms: 1000, overall_timeout_ms: 200,
  } })
  deadline.adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  deadline.adapter.readHook = async ({ offset }) => {
    if (offset >= 3) deadline.advance(250)
  }
  await assert.rejects(deadline.service.open(openArgs()), (error) => error.code === 'expired')
  assert.equal(deadline.service.activeTransfers, 0)
  assert.equal(deadline.service.describe().reservedBytes, 0)
  assert.equal(deadline.adapter.closeCalls.at(-1).cancel, true)
  assert.deepEqual(deadline.spoolEntries(), [])

  const idle = makeService({ policy: {
    max_total_bytes: 64, max_chunk_bytes: 3, max_concurrent: 2, idle_timeout_ms: 100, overall_timeout_ms: 5000,
  } })
  idle.adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  idle.adapter.readHook = async ({ offset }) => {
    if (offset < 3) return
    idle.advance(150)
    assert.equal(idle.service.sweep(), 1)
  }
  await assert.rejects(idle.service.open(openArgs()), (error) => error.code === 'expired')
  assert.equal(idle.service.activeTransfers, 0)
  assert.deepEqual(idle.spoolEntries(), [])
})

test('host stop aborts an in-flight spool and releases its reservation', async () => {
  const { service, adapter, spoolEntries } = makeService()
  adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  let release
  const blocked = new Promise((resolve) => { release = resolve })
  let started
  const reading = new Promise((resolve) => { started = resolve })
  adapter.readHook = async ({ offset }) => {
    if (offset !== 0) return
    started()
    await blocked
  }
  const opening = service.open(openArgs())
  await reading
  assert.equal(service.activeTransfers, 1)
  assert.equal(service.describe().reservedBytes, 10)
  assert.equal(service.disposeAll('host_stop'), 1)
  release()
  await assert.rejects(opening, (error) => error.code === 'unavailable')
  assert.equal(service.activeTransfers, 0)
  assert.equal(service.describe().reservedBytes, 0)
  assert.equal(adapter.closeCalls.at(-1).cancel, true)
  assert.deepEqual(spoolEntries(), [])
})

test('per-device concurrency and declared-byte reservations fail explicitly while streaming', async () => {
  const concurrency = makeService({ policy: {
    max_total_bytes: 64, max_chunk_bytes: 3, max_concurrent: 1, idle_timeout_ms: 1000, overall_timeout_ms: 5000,
  } })
  concurrency.adapter.attach({ ref: 'a1', bytes: Buffer.from('abc') })
  concurrency.adapter.attach({ ref: 'a2', bytes: Buffer.from('def') })
  let release
  const blocked = new Promise((resolve) => { release = resolve })
  let started
  const reading = new Promise((resolve) => { started = resolve })
  concurrency.adapter.readHook = async ({ offset }) => {
    if (offset !== 0) return
    started()
    await blocked
  }
  const first = concurrency.service.open(openArgs())
  await reading
  await assert.rejects(concurrency.service.open(openArgs({ attachmentRef: 'a2' })), (error) => error.code === 'rate_limited')
  release()
  assert.equal((await first).size, 3)
  assert.equal((await concurrency.service.open(openArgs({ attachmentRef: 'a2' }))).size, 3)

  const reservation = makeService({ policy: {
    max_total_bytes: 10, max_chunk_bytes: 4, max_concurrent: 4, idle_timeout_ms: 1000, overall_timeout_ms: 5000,
  } })
  reservation.adapter.policy.max_total_bytes = 10
  reservation.adapter.attach({ ref: 'a1', bytes: Buffer.alloc(8) })
  reservation.adapter.attach({ ref: 'a2', bytes: Buffer.alloc(8) })
  let releaseBytes
  const blockedBytes = new Promise((resolve) => { releaseBytes = resolve })
  let startedBytes
  const readingBytes = new Promise((resolve) => { startedBytes = resolve })
  reservation.adapter.readHook = async ({ offset }) => {
    if (offset !== 0) return
    startedBytes()
    await blockedBytes
  }
  const held = reservation.service.open(openArgs())
  await readingBytes
  assert.equal(reservation.service.describe().reservedBytes, 8)
  await assert.rejects(reservation.service.open(openArgs({ attachmentRef: 'a2' })), (error) => error.code === 'rate_limited')
  releaseBytes()
  await held
  assert.equal(reservation.service.describe().reservedBytes, 0)
  assert.equal((await reservation.service.open(openArgs({ attachmentRef: 'a2' }))).size, 8)
})

test('a shared blob opens independently from two authorized sessions', async () => {
  const { service, adapter } = makeService({ adapterPolicy: {
    max_total_bytes: 64, max_chunk_bytes: 32, max_concurrent: 2, idle_timeout_ms: 30_000, overall_timeout_ms: 120_000,
  } })
  const bytes = Buffer.from('shared-bytes')
  adapter.attach({ sessionId: 's1', ref: 'a1', bytes })
  adapter.attach({ sessionId: 's2', ref: 'a2', bytes })
  const one = await service.open(openArgs())
  const two = await service.open(openArgs({ sessionId: 's2', attachmentRef: 'a2' }))
  assert.notEqual(one.object.object.object_id, two.object.object.object_id)
  assert.notDeepEqual(one.object.key, two.object.key)
  assert.equal(one.size, bytes.length)
  assert.equal(two.size, bytes.length)
  assert.equal(service.activeTransfers, 0)
})

test('device revocation and channel loss abort an in-flight spool', async () => {
  const revoked = makeService()
  revoked.adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  let releaseRevoke
  const blockedRevoke = new Promise((resolve) => { releaseRevoke = resolve })
  let startedRevoke
  const readingRevoke = new Promise((resolve) => { startedRevoke = resolve })
  revoked.adapter.readHook = async ({ offset }) => {
    if (offset !== 0) return
    startedRevoke()
    await blockedRevoke
  }
  const openingRevoke = revoked.service.open(openArgs())
  await readingRevoke
  assert.equal(revoked.service.revokeDevice('device-1'), 1)
  releaseRevoke()
  await assert.rejects(openingRevoke, (error) => error.code === 'forbidden')
  assert.equal(revoked.service.activeTransfers, 0)
  assert.equal(revoked.adapter.closeCalls.at(-1).cancel, true)
  assert.deepEqual(revoked.spoolEntries(), [])

  const closed = makeService()
  closed.adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  let releaseChannel
  const blockedChannel = new Promise((resolve) => { releaseChannel = resolve })
  let startedChannel
  const readingChannel = new Promise((resolve) => { startedChannel = resolve })
  closed.adapter.readHook = async ({ offset }) => {
    if (offset !== 0) return
    startedChannel()
    await blockedChannel
  }
  const openingChannel = closed.service.open(openArgs())
  await readingChannel
  assert.equal(closed.service.cancelChannel('device-1', 'channel-1', 'channel_closed'), 1)
  releaseChannel()
  await assert.rejects(openingChannel, (error) => error.code === 'unavailable')
  assert.equal(closed.service.activeTransfers, 0)
  assert.deepEqual(closed.spoolEntries(), [])
})

test('diagnostics use only safe correlation, count, limit and stage fields', async () => {
  const { service, adapter, logs } = makeService()
  const name = 'private-transcript-name.txt'
  const payload = 'TOP-SECRET-ATTACHMENT-BYTES'
  adapter.attach({ ref: 'a1', bytes: Buffer.from(payload), name, mediaType: 'application/octet-stream' })
  await service.open(openArgs())
  assert.ok(logs.length > 0)
  const serialized = JSON.stringify(logs)
  assert.equal(serialized.includes(payload), false)
  assert.equal(serialized.includes(name), false)
  const allowed = new Set([
    'level', 'event', 'stage', 'code', 'bytes', 'limit', 'reason', 'final', 'offset',
    'request', 'trace', 'device', 'channel', 'transfer', 'count',
  ])
  for (const record of logs) {
    for (const key of Object.keys(record)) assert.ok(allowed.has(key), `unexpected log field ${key}`)
  }
})

test('request routing exposes the open attachment typed result payload', async () => {
  const { adapter, relay, spoolDir } = makeService()
  adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  const store = new StateStore({ path: ':memory:', now: () => 1000 })
  const service = new CommandService({
    store,
    adapter,
    events: { readHistory: async () => ({}) },
    hostId: 'host-1',
    now: () => 1000,
    codec: proto,
    attachments: undefined,
    security: null,
    relay,
    spoolDir,
    ttlMs: 12 * 60 * 60 * 1000,
  })
  const request = (overrides = {}) => ({
    request_id: `request-${Math.random().toString(16).slice(2)}`,
    host_id: 'host-1',
    device_id: 'device-1',
    channel_id: 'channel-1',
    kind: 'REQUEST_KIND_QUERY',
    expires_at_unix_ms: 100_000,
    trace_id: 'trace-1',
    protocol_version: 1,
    ...overrides,
  })
  const session = { host_id: 'host-1', session_id: 's1' }
  const opened = await service.handle({
    request: request(),
    payload: { open_attachment: { session, attachment_ref: 'a1' } },
  })
  assert.equal(opened.status, 'succeeded')
  const metadata = opened.response.open_attachment_result.attachment
  assert.equal(metadata.size, 10)
  assert.equal(metadata.attachment_ref, 'a1')
  assert.equal(metadata.transfer_id, undefined)
  assert.equal(metadata.object.plaintext_bytes, 10)
  assert.equal(metadata.object.object.purpose, 'PAYLOAD_PURPOSE_ATTACHMENT_PART')

  // A device-declared HTTPS result bound lowers the effective chunk below the
  // source policy.
  const bounded = await service.handle({
    request: request({ transport: { result_max_bytes: 8192, grant_generation: 1, revocation_generation: 1 } }),
    payload: { open_attachment: { session, attachment_ref: 'a1' } },
  })
  assert.equal(bounded.status, 'succeeded')
  const boundedMetadata = bounded.response.open_attachment_result.attachment
  assert.ok(boundedMetadata.policy.max_chunk_bytes > 0 && boundedMetadata.policy.max_chunk_bytes < 8192)

  const foreign = await service.handle({
    request: request(),
    payload: { open_attachment: { session: { host_id: 'host-2', session_id: 's1' }, attachment_ref: 'a1' } },
  })
  assert.equal(foreign.status, 'failed')
  assert.equal(foreign.errorCode, 'forbidden')
})

test('an adapter without attachment support reports unsupported and reads no bytes', async () => {
  const store = new StateStore({ path: ':memory:', now: () => 1000 })
  const adapter = new TestSource({ sessions: [{ sessionId: 's1', running: false }] })
  let reads = 0
  adapter.openAttachment = async () => { reads++; throw Object.assign(new Error('unsupported'), { code: 'unsupported_capability' }) }
  const service = new CommandService({ store, adapter, events: {}, hostId: 'host-1', now: () => 1000, codec: proto })
  const result = await service.handle({
    request: {
      request_id: 'request-1', host_id: 'host-1', device_id: 'device-1', channel_id: 'channel-1',
      kind: 'REQUEST_KIND_QUERY', expires_at_unix_ms: 100_000, protocol_version: 1,
    },
    payload: { open_attachment: { session: { host_id: 'host-1', session_id: 's1' }, attachment_ref: 'a1' } },
  })
  assert.equal(result.status, 'failed')
  assert.equal(result.errorCode, 'unsupported_capability')
  assert.equal(reads, 1)
})

test('a lower device receive envelope caps the effective chunk', async () => {
  const { service, adapter } = makeService({
    adapterPolicy: {
      max_total_bytes: 1 << 20, max_chunk_bytes: 60 * 1024, max_concurrent: 2,
      idle_timeout_ms: 30_000, overall_timeout_ms: 120_000,
    },
    receiveEnvelope: 4096,
  })
  adapter.attach({ ref: 'a1', bytes: Buffer.alloc(9000) })
  const opened = await service.open(openArgs())
  assert.equal(opened.policy.max_chunk_bytes, 4096 - 2048 - 1024)
})

test('chunk allowance derives from encoded result and envelope geometry', () => {
  assert.equal(effectiveChunkBytes({ maxChunkBytes: 60 * 1024, resultMaxBytes: 16 * 1024 * 1024, envelopeBytes: 16 * 1024 * 1024 }), 60 * 1024)
  const small = effectiveChunkBytes({ maxChunkBytes: 60 * 1024, resultMaxBytes: 8192 })
  assert.ok(small > 0 && small < 8192)
  assert.equal(effectiveChunkBytes({ maxChunkBytes: 60 * 1024, resultMaxBytes: 2048 }), 0)
  assert.equal(effectiveChunkBytes({ maxChunkBytes: 60 * 1024, envelopeBytes: 4096 }), 4096 - 2048 - 1024)
  assert.equal(defaultAttachmentPolicy({ packetBytes: 8192, bulkConcurrency: 2, transferTimeoutMs: 60 }).max_chunk_bytes, 4096)
  assert.equal(safeSuggestion('../../etc/passwd'), 'passwd')
  assert.equal(safeSuggestion('a\u0000b.txt'), 'ab.txt')
})

test('the Host request router carries attachment queries over the encrypted path', async () => {
  const adapter = new AttachmentTestSource({ sessions: [{ sessionId: 's1', running: false }] })
  adapter.policy = {
    max_total_bytes: 1024, max_chunk_bytes: 4, max_concurrent: 2,
    idle_timeout_ms: 30_000, overall_timeout_ms: 120_000,
  }
  adapter.attach({ ref: 'a1', bytes: Buffer.from('router-bytes'), name: 'report.txt' })
  const harness = await startHarness({ adapter })
  try {
    const device = await harness.newPairedDevice('device-1')
    const session = { host_id: 'host-1', session_id: 's1' }
    const opened = await device.query({ open_attachment: { session, attachment_ref: 'a1' } })
    assert.equal(opened.status, 'succeeded')
    const metadata = opened.response.open_attachment_result.attachment
    assert.equal(metadata.size, 12)
    assert.equal(metadata.name, 'report.txt')
    assert.equal(metadata.policy.max_chunk_bytes, 4)
    assert.equal(metadata.transfer_id, undefined)
    assert.equal(metadata.object.plaintext_bytes, 12)
    assert.equal(metadata.object.object.ciphertext_bytes > 12, true)
  } finally {
    await harness.stop()
  }
})