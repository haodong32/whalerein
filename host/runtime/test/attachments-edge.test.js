import test from 'node:test'
import assert from 'node:assert/strict'
import { mkdtempSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { AttachmentService } from '../src/attachments/service.js'
import { AttachmentTestSource } from './support/attachment-source.js'
import { fakeAttachmentRelay } from './support/attachment-relay.js'

// Branch-focused coverage for attachment declaration binding and terminal
// failure paths. Every case asserts the externally visible wire code and that
// no reservation survives the rejection.

function fixture({ adapterPolicy, policy = null, receiveEnvelope = 16 * 1024 * 1024 } = {}) {
  let now = 1000
  const adapter = new AttachmentTestSource({ now: () => now, sessions: [{ sessionId: 's1', running: false }], policy: adapterPolicy })
  const services = { getChannel: id => (id === 'channel-1' ? { deviceId: 'device-1', channelId: 'channel-1' } : null), getChannelReceive: () => ({ budget: { envelope_bytes: receiveEnvelope } }) }
  const service = new AttachmentService({
    hostId: 'host-1', adapter, security: services,
    store: { isRevoked: () => false },
    logger: { info() {}, warn() {}, error() {} },
    now: () => now, policy, envelopeBytes: 16 * 1024 * 1024, timers: false,
    relay: fakeAttachmentRelay(),
    spoolDir: mkdtempSync(join(tmpdir(), 'whalerein-spool-')),
  })
  return { service, adapter, advance: ms => { now += ms } }
}

const args = overrides => ({
  request: { request_id: 'request-1', trace_id: 'trace-1', host_id: 'host-1' },
  deviceId: 'device-1', channelId: 'channel-1', sessionId: 's1', attachmentRef: 'a1',
  ...overrides,
})

async function openMutated(adapter, service, mutate, request = args().request) {
  const original = adapter.openAttachment.bind(adapter)
  adapter.openAttachment = async (...call) => {
    const opened = await original(...call)
    return mutate(opened) ?? opened
  }
  return service.open(args({ request }))
}

test('open rejects an attachment declaration that does not bind the requested object', async () => {
  const cases = [
    { mutate: opened => { opened.attachment.available = false }, code: 'not_found', name: 'unavailable object' },
    { mutate: opened => { opened.attachment.attachment_ref = 'other' }, code: 'forbidden', name: 'foreign ref' },
    { mutate: opened => { opened.attachment.session.host_id = 'host-2' }, code: 'forbidden', name: 'foreign host' },
    { mutate: opened => { opened.attachment.session.session_id = 's2' }, code: 'forbidden', name: 'foreign session' },
    { mutate: opened => { opened.attachment.size = -1 }, code: 'invalid_argument', name: 'negative size' },
    { mutate: opened => { opened.attachment.size = 1.5 }, code: 'invalid_argument', name: 'fractional size' },
    { mutate: opened => { opened.policy = { max_chunk_bytes: 0 } }, code: 'invalid_argument', name: 'invalid policy' },
  ]
  for (const entry of cases) {
    const { service, adapter } = fixture()
    adapter.attach({ ref: 'a1', bytes: Buffer.from('abc') })
    await assert.rejects(openMutated(adapter, service, entry.mutate), error => error.code === entry.code, entry.name)
    assert.equal(service.activeTransfers, 0, `${entry.name} leaves no transfer`)
    assert.equal(service.describe().reservedBytes, 0, `${entry.name} leaves no reservation`)
  }

  // A wrong authoritative session and an invalid per-request result bound fail
  // before a native open is attempted.
  const wrongSession = fixture()
  wrongSession.adapter.attach({ ref: 'a1', bytes: Buffer.from('abc') })
  wrongSession.adapter.getSession = async () => ({ sessionId: 'other' })
  await assert.rejects(wrongSession.service.open(args()), error => error.code === 'not_found')
  assert.equal(wrongSession.adapter.opens, 0)

  const invalidBound = fixture()
  invalidBound.adapter.attach({ ref: 'a1', bytes: Buffer.from('abc') })
  await assert.rejects(invalidBound.service.open(args({ request: { ...args().request, transport: { result_max_bytes: 'invalid' } } })), error => error.code === 'invalid_argument')
  await assert.rejects(invalidBound.service.open(args({ request: { ...args().request, transport: { result_max_bytes: 2500 } } })), error => error.code === 'payload_too_large')
})

test('open contains a throwing iterator close and unsupported adapters', async () => {
  const throwing = fixture()
  throwing.adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  // Force a pre-read failure after the reader was returned so the catch path
  // has to dispose an iterator it has not wrapped yet.
  const original = throwing.adapter.openAttachment.bind(throwing.adapter)
  throwing.adapter.openAttachment = async (...call) => {
    const opened = await original(...call)
    opened.attachment.size = Number.MAX_SAFE_INTEGER
    opened.reader.close = async () => { throw new Error('iterator close failed') }
    return opened
  }
  await assert.rejects(throwing.service.open(args()), error => error.code === 'payload_too_large')
  assert.equal(throwing.service.activeTransfers, 0)

  const unsupported = fixture()
  unsupported.adapter.attach({ ref: 'a1', bytes: Buffer.from('abc') })
  const withReader = unsupported.adapter.openAttachment.bind(unsupported.adapter)
  unsupported.adapter.openAttachment = async (...call) => {
    const opened = await withReader(...call)
    delete opened.reader
    return opened
  }
  await assert.rejects(unsupported.service.open(args()), error => error.code === 'unsupported_capability')
  assert.equal(unsupported.service.activeTransfers, 0)
})
