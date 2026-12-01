import test from 'node:test'
import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'

import {
  FALLBACK_MEDIA_TYPE,
  createAttachmentHandles,
  normalizeMediaType,
} from '../src/attachments.js'

function service(overrides = {}) {
  return {
    readImage: async () => ({ data: new Uint8Array([7, 8, 9]) }),
    readFileStream: async function* () {
      yield new Uint8Array([1, 2])
      yield new Uint8Array([3, 4, 5])
    },
    ...overrides,
  }
}

test('media types normalize to a token or octet-stream for every kind', () => {
  assert.equal(normalizeMediaType('text/plain'), 'text/plain')
  assert.equal(normalizeMediaType('image/png'), 'image/png')
  assert.equal(normalizeMediaType('application/vnd.acme+json'), 'application/vnd.acme+json')
  for (const value of ['', '   ', 'image/png; charset=binary', 'text/plain\r\n', 'a'.repeat(129), 42, null, undefined]) {
    assert.equal(normalizeMediaType(value), FALLBACK_MEDIA_TYPE, String(value))
  }
})

test('a file attachment with no media type still opens as octet-stream', async () => {
  const handles = createAttachmentHandles(() => service())
  const opened = await handles.openAttachment(JSON.stringify({ attachmentId: 'a', bytes: 5, name: 'x.bin' }))
  assert.equal(opened.media_type, FALLBACK_MEDIA_TYPE)
  assert.equal(opened.size, 5)
  assert.equal(opened.name, 'x.bin')
  const first = await handles.pullAttachment(opened.handle, 0, 2)
  assert.deepEqual([...Buffer.from(first.data, 'base64')], [1, 2])
  assert.equal(first.final, false)
  const second = await handles.pullAttachment(opened.handle, 2, 8)
  assert.deepEqual([...Buffer.from(second.data, 'base64')], [3, 4, 5])
  assert.equal(second.final, true)
  assert.equal(second.sha256, createHash('sha256').update(Buffer.from([1, 2, 3, 4, 5])).digest('hex'))
  assert.deepEqual(await handles.closeAttachment(opened.handle, false), { closed: true, cancelled: false })
  assert.equal(handles.size, 0)
})

test('an image attachment with no media type keeps the image path and falls back', async () => {
  const reads = []
  const handles = createAttachmentHandles(() => service({
    readImage: async (ref) => {
      reads.push(ref)
      return { data: new Uint8Array([1, 2, 3]) }
    },
  }))
  const opened = await handles.openAttachment(JSON.stringify({ attachmentId: 'img', mediaType: '', width: 2, height: 2 }))
  assert.equal(opened.media_type, FALLBACK_MEDIA_TYPE)
  assert.equal(opened.size, 3)
  assert.equal(reads.length, 1)
  const pulled = await handles.pullAttachment(opened.handle, 0, 16)
  assert.deepEqual([...Buffer.from(pulled.data, 'base64')], [1, 2, 3])
  assert.equal(pulled.final, true)
})

test('a valid image media type is preserved', async () => {
  const handles = createAttachmentHandles(() => service())
  const opened = await handles.openAttachment(JSON.stringify({ attachmentId: 'img', mediaType: 'image/png' }))
  assert.equal(opened.media_type, 'image/png')
  assert.equal(opened.size, 3)
})

test('an invalid image parameter falls back before routing', async () => {
  const reads = []
  const handles = createAttachmentHandles(() => service({
    readFileStream: async function* () {
      reads.push('file')
      yield new Uint8Array([4, 5])
    },
  }))
  const opened = await handles.openAttachment(JSON.stringify({
    attachmentId: 'img', mediaType: 'image/png; charset=binary', bytes: 2,
  }))
  assert.equal(opened.media_type, FALLBACK_MEDIA_TYPE)
  await handles.pullAttachment(opened.handle, 0, 8)
  assert.deepEqual(reads, ['file'])
})

test('attachment failures are explicit and handles are isolated', async () => {
  assert.equal(normalizeMediaType(new Uint8Array(1)), FALLBACK_MEDIA_TYPE)
  const missing = createAttachmentHandles(() => null)
  await assert.rejects(missing.openAttachment('{}'), /attachments unavailable/)

  const invalid = createAttachmentHandles(() => service())
  await assert.rejects(invalid.openAttachment('not json'), /invalid attachment reference/)

  const badImage = createAttachmentHandles(() => service({ readImage: async () => ({ data: null }) }))
  await assert.rejects(badImage.openAttachment(JSON.stringify({ mediaType: 'image/png' })), /attachment read failed/)

  const noStream = createAttachmentHandles(() => service({ readFileStream: undefined }))
  await assert.rejects(noStream.openAttachment(JSON.stringify({ mediaType: 'text/plain' })), /file attachments unavailable/)

  const handles = createAttachmentHandles(() => service())
  await assert.rejects(handles.pullAttachment('missing', 0, 1), /attachment handle is not open/)
  await assert.rejects(handles.pullAttachment('missing', 0, 1), /attachment handle is not open/)
  const opened = await handles.openAttachment(JSON.stringify({ mediaType: 'text/plain', bytes: 5 }))
  await assert.rejects(handles.pullAttachment(opened.handle, 1, 1), /attachment offset mismatch/)
  assert.deepEqual(await handles.closeAttachment('missing', true), { closed: false, cancelled: false })
  assert.equal((await handles.closeAttachment(opened.handle, true)).cancelled, true)
})
