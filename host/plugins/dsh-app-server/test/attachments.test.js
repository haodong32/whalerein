import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { test } from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
import { createAttachments, normalizeMediaType } from '../src/attachments.js'
import { createApprovalArbiter } from '@whalerein/app-server-kit'
import { ERROR } from '../src/constants.js'

const MB = 1024 * 1024
const HASH = 'sha256:' + 'a'.repeat(64)
const SESSION = 'fixture'
const BYTES = Buffer.alloc(10 * MB, 19)
const file = { attachmentId: HASH, bytes: BYTES.length, name: 'fixture.bin' }
const image = { ...file, mediaType: 'image/png; invalid', width: 2, height: 2 }
const open = ref => ({ session_id: SESSION, attachment_ref: ref })
const consumer = () => ({ cleanups: new Set(), signal: new AbortController().signal })
const service = {
  readImage: async () => ({ data: BYTES }),
  async *readFileStream() {
    for (let offset = 0; offset < BYTES.length; offset += 300_000) {
      yield BYTES.subarray(offset, offset + 300_000)
    }
  },
}

test('normalizes media types with strict ASCII grammar', () => {
  for (const invalid of [null, '', 'x'.repeat(129), 'text/plain; charset=utf8', 'image/png\n', 'x/图']) {
    assert.equal(normalizeMediaType(invalid), 'application/octet-stream')
  }
  assert.equal(normalizeMediaType('application/vnd.x-0+ext'), 'application/vnd.x-0+ext')
  assert.deepEqual(createAttachments(null), {})
})

test('pulls 10 MiB with exact offsets, checksums and interleaved approvals', async () => {
  const methods = createAttachments(service)
  const client = consumer()
  const arbiter = createApprovalArbiter()
  const notices = []
  client.notify = (method, params) => notices.push([method, params])
  arbiter.methods['approval.subscribe']({}, client)
  const { handle, size, media_type } = await methods['attachment.open'](open(JSON.stringify(file)), client)
  assert.equal(size, BYTES.length)
  assert.equal(media_type, 'application/octet-stream')
  const hash = createHash('sha256')
  for (let offset = 0; offset < size; offset += MB) {
    const chunk = await methods['attachment.pull']({ handle, offset }, client)
    hash.update(Buffer.from(chunk.data_base64, 'base64'))
    assert.equal(chunk.length, MB)
    assert.equal(chunk.final, offset === size - MB)
    if (offset === 0) {
      assert.deepEqual(await methods['attachment.pull']({ handle, offset }, client), chunk)
      assert.deepEqual(await methods['attachment.pull']({ handle, offset, max_bytes: 2 * MB }, client), chunk)
      await assert.rejects(methods['attachment.pull']({ handle, offset, max_bytes: 1 }, client), {
        code: ERROR.GUARD_MISMATCH,
      })
    }
    if (offset === 2 * MB) {
      const pending = arbiter.requestApproval({ agent: { session: { id: SESSION } } }, () => 'rejected')
      await pending
      assert.deepEqual(notices.map(([method, payload]) => [method, payload.kind]), [
        ['approval.changed', 'asked'], ['approval.changed', 'resolved'],
      ])
    }
    if (chunk.final) {
      assert.equal(chunk.total_size, size)
      assert.equal(chunk.sha256_hex, hash.digest('hex'))
    }
  }
  await assert.rejects(methods['attachment.pull']({ handle, offset: size }, client), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(methods['attachment.pull']({ handle, offset: 0 }, consumer()), { code: ERROR.NOT_FOUND })
  assert.deepEqual(await methods['attachment.close']({ handle }, client), { ok: true })
  arbiter.close()
})

test('bounds image reads, file handles and lifetime even across clients', async () => {
  let reads = 0
  const methods = createAttachments({
    ...service,
    async readImage() { reads++; return { data: BYTES } },
  }, { imageBudget: BYTES.length, ttlMs: 100 })
  const a = consumer()
  const b = consumer()
  const result = await methods['attachment.open'](open(image), a)
  assert.equal(result.media_type, 'application/octet-stream')
  assert.equal(reads, 1)
  await assert.rejects(methods['attachment.open'](open(image), b), { code: ERROR.LIMIT_EXCEEDED })
  assert.equal(reads, 1)
  for (const cleanup of a.cleanups) await cleanup()
  const { handle } = await methods['attachment.open'](open(image), b)
  assert.equal((await methods['attachment.pull']({ handle, offset: 0, max_bytes: BYTES.length }, b)).length, 4 * MB)
  await assert.rejects(methods['attachment.pull']({ handle, offset: -1 }, b), { code: ERROR.INVALID_PARAMS })
  for (let count = 0; count < 15; count++) await methods['attachment.open'](open(file), b)
  await assert.rejects(methods['attachment.open'](open(file), b), { code: ERROR.LIMIT_EXCEEDED })
  await delay(115)
  await assert.rejects(methods['attachment.pull']({ handle, offset: 0 }, b), { code: ERROR.NOT_FOUND })
  await assert.rejects(methods['attachment.open'](open('invalid json'), b), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(methods['attachment.open'](open({}), b), { code: ERROR.INVALID_PARAMS })
  await assert.rejects(methods['attachment.open']({ attachment_ref: file }, b), { code: ERROR.INVALID_PARAMS })
})

test('retries replay the last chunk only within the requested max_bytes', async () => {
  const methods = createAttachments(service)
  const client = consumer()
  const { handle, size } = await methods['attachment.open'](open(JSON.stringify(file)), client)
  const first = await methods['attachment.pull']({ handle, offset: 0, max_bytes: MB }, client)
  assert.equal(first.length, MB)
  assert.deepEqual(await methods['attachment.pull']({ handle, offset: 0, max_bytes: 2 * MB }, client), first)
  await assert.rejects(methods['attachment.pull']({ handle, offset: 0, max_bytes: MB - 1 }, client), {
    code: ERROR.GUARD_MISMATCH, message: 'retry max_bytes is smaller than the last chunk',
  })
  // A rejected smaller retry must not advance or corrupt the transfer.
  const next = await methods['attachment.pull']({ handle, offset: MB, max_bytes: MB }, client)
  assert.equal(next.offset, MB)
  assert.equal(next.length, MB)
  assert.ok(size > 2 * MB)
  await methods['attachment.close']({ handle }, client)
})

test('a concurrent pull cannot return an in-flight chunk beyond the requested max_bytes', async () => {
  const gate = Promise.withResolvers()
  const data = Buffer.alloc(64, 7)
  const methods = createAttachments({
    readImage: async () => ({ data }),
    async *readFileStream() {
      yield data.subarray(0, 8)
      await gate.promise
      yield data.subarray(8)
    },
  })
  const client = consumer()
  const { handle } = await methods['attachment.open'](open(JSON.stringify({ ...file, bytes: data.length })), client)
  const first = methods['attachment.pull']({ handle, offset: 0, max_bytes: 32 }, client)
  const second = assert.rejects(methods['attachment.pull']({ handle, offset: 0, max_bytes: 4 }, client), {
    code: ERROR.GUARD_MISMATCH, message: 'max_bytes is smaller than the chunk being read',
  })
  gate.resolve()
  assert.equal((await first).length, 32)
  await second
  await methods['attachment.close']({ handle }, client)
})
