import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { test } from 'node:test'
import { setTimeout as delay } from 'node:timers/promises'
import { createAttachments, normalizeMediaType } from '../index.js'
import { createApprovalArbiter } from '../index.js'
import { ERROR } from '../index.js'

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
  // Finishing an open handle makes it eligible for eviction so a busy Host can
  // open another attachment without waiting for TTL expiry.
  const finished = await methods['attachment.open'](open(file), a)
  let off = 0
  while (off < BYTES.length) {
    const chunk = await methods['attachment.pull']({ handle: finished.handle, offset: off, max_bytes: 4 * MB }, a)
    off += chunk.length
    if (chunk.final) break
  }
  for (let count = 0; count < 15; count++) await methods['attachment.open'](open(file), a)
  const replacement = await methods['attachment.open'](open(file), a)
  assert.ok(replacement.handle)
  await assert.rejects(methods['attachment.pull']({ handle: finished.handle, offset: 0 }, a), {
    code: ERROR.NOT_FOUND,
  })
  for (const cleanup of a.cleanups) await cleanup()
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

test('concurrent pulls at a different offset reject invalid params without corrupting the transfer', async () => {
  const methods = createAttachments(service)
  const client = consumer()
  const { handle, size } = await methods['attachment.open'](open(image), client)
  // Buffered/image pulls complete synchronously, so the next offset is already
  // current while the in-flight marker stays set until the microtask settles.
  // Pipelined pulls for that next offset must be rejected instead of receiving
  // the chunk that just completed.
  const first = methods['attachment.pull']({ handle, offset: 0, max_bytes: MB }, client)
  const nextOffset = methods['attachment.pull']({ handle, offset: MB, max_bytes: MB }, client)
  const smallerBound = methods['attachment.pull']({ handle, offset: MB, max_bytes: 4 }, client)
  const settled = await Promise.allSettled([first, nextOffset, smallerBound])
  assert.equal(settled[0].status, 'fulfilled')
  assert.equal(settled[0].value.offset, 0)
  assert.equal(settled[0].value.length, MB)
  assert.equal(settled[1].status, 'rejected', 'a pull for the next offset must not resolve with another chunk')
  assert.equal(settled[1].reason.code, ERROR.INVALID_PARAMS)
  assert.equal(settled[2].status, 'rejected', 'a smaller max_bytes must not mask the offset mismatch')
  assert.equal(settled[2].reason.code, ERROR.INVALID_PARAMS)
  // Rejections must not close, advance or otherwise poison the transfer.
  const next = await methods['attachment.pull']({ handle, offset: MB, max_bytes: MB }, client)
  assert.equal(next.offset, MB)
  assert.equal(next.length, MB)
  assert.ok(size > 2 * MB)
  await methods['attachment.close']({ handle }, client)
})

test('concurrent replay at the in-flight offset shares the in-flight chunk and keeps the suffix readable', async () => {
  const gate = Promise.withResolvers()
  const data = Buffer.alloc(96, 7)
  const methods = createAttachments({
    readImage: async () => ({ data }),
    async *readFileStream() {
      yield data.subarray(0, 8)
      await gate.promise
      yield data.subarray(8, 48)
      yield data.subarray(48)
    },
  })
  const client = consumer()
  const { handle } = await methods['attachment.open'](open({ ...file, bytes: data.length }), client)
  const first = methods['attachment.pull']({ handle, offset: 0, max_bytes: 32 }, client)
  const replay = methods['attachment.pull']({ handle, offset: 0, max_bytes: 64 }, client)
  const tooSmall = assert.rejects(methods['attachment.pull']({ handle, offset: 0, max_bytes: 4 }, client), {
    code: ERROR.GUARD_MISMATCH, message: 'max_bytes is smaller than the chunk being read',
  })
  gate.resolve()
  const [chunk, repeated] = await Promise.all([first, replay])
  assert.equal(chunk.offset, 0)
  assert.equal(chunk.length, 32)
  assert.deepEqual(repeated, chunk)
  await tooSmall
  const next = await methods['attachment.pull']({ handle, offset: 32, max_bytes: 32 }, client)
  assert.equal(next.offset, 32)
  assert.equal(next.length, 32)
  await methods['attachment.close']({ handle }, client)
})
