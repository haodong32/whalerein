// Crash spool recovery and per-Host spool directory ownership.
import test from 'node:test'
import assert from 'node:assert/strict'
import { randomBytes } from 'node:crypto'
import {
  chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, statSync, writeFileSync,
} from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import {
  AttachmentSpool, attachmentSpoolDirectory, prepareAttachmentSpoolDirectory,
} from '../src/attachments/spool.js'
import { AttachmentService } from '../src/attachments/service.js'
import { attachmentAad } from '../src/attachments/stream.js'
import { AttachmentTestSource } from './support/attachment-source.js'
import { fakeAttachmentRelay } from './support/attachment-relay.js'

function spoolService(spoolDir) {
  const adapter = new AttachmentTestSource({
    sessions: [{ sessionId: 's1', running: false }],
    policy: {
      max_total_bytes: 64,
      max_chunk_bytes: 4,
      max_concurrent: 2,
      idle_timeout_ms: 30_000,
      overall_timeout_ms: 120_000,
    },
  })
  const service = new AttachmentService({
    hostId: 'host-1',
    adapter,
    logger: { info() {}, warn() {}, error() {}, debug() {} },
    now: () => 1_000,
    timers: false,
    relay: fakeAttachmentRelay(),
    spoolDir,
  })
  return { service, adapter }
}

test('the spool directory is derived from the state directory, not /tmp at large', () => {
  const root = mkdtempSync(join(tmpdir(), 'whalerein-spool-root-'))
  const one = attachmentSpoolDirectory({ stateDir: '/srv/hosts/one', root })
  const same = attachmentSpoolDirectory({ stateDir: '/srv/hosts/one', root })
  const other = attachmentSpoolDirectory({ stateDir: '/srv/hosts/two', root })
  assert.equal(one, same)
  assert.notEqual(one, other)
  assert.equal(one.startsWith(join(root, 'whalerein-attachment-spool-')), true)
  assert.equal(attachmentSpoolDirectory({ hostId: 'host-a', root }), attachmentSpoolDirectory({ hostId: 'host-a', root }))
  assert.notEqual(
    attachmentSpoolDirectory({ hostId: 'host-a', root }),
    attachmentSpoolDirectory({ hostId: 'host-b', root }),
  )
  assert.throws(() => prepareAttachmentSpoolDirectory(''), TypeError)
})

test('startup removes a stale spool file but keeps unrelated files', () => {
  const dir = mkdtempSync(join(tmpdir(), 'whalerein-spool-recover-'))
  const stale = join(dir, 'whalerein-attachment-deadbeef')
  const unrelated = join(dir, 'keep.txt')
  writeFileSync(stale, 'crashed ciphertext', { mode: 0o600 })
  writeFileSync(unrelated, 'not a spool', { mode: 0o600 })
  chmodSync(dir, 0o755)

  spoolService(dir)
  assert.equal(existsSync(stale), false, 'a SIGKILL leftover is reaped at startup')
  assert.equal(existsSync(unrelated), true, 'unrelated files are never touched')
  assert.equal(statSync(dir).mode & 0o777, 0o700, 'the spool directory is owner only')
  assert.deepEqual(readdirSync(dir), ['keep.txt'])
})

test('a live spool created after startup survives until it is closed', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'whalerein-spool-live-'))
  spoolService(dir)
  const key = randomBytes(32)
  const nonce = randomBytes(7)
  const aad = attachmentAad(nonce, 3)
  const spool = await AttachmentSpool.create({ key, nonce, aad, dir })
  await spool.push(Buffer.from('abc'))
  assert.equal(existsSync(spool.path), true, 'startup recovery is one-shot, not a periodic reaper')
  const finished = await spool.finish()
  assert.equal(existsSync(finished.path), true)
  await finished.dispose()
  assert.equal(existsSync(finished.path), false)
  assert.deepEqual(readdirSync(dir), [])
})

test('normal attachment paths unlink their spool file', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'whalerein-spool-normal-'))
  const { service, adapter } = spoolService(dir)
  adapter.attach({ ref: 'a1', bytes: Buffer.from('abcdefghij') })
  await service.open({
    request: { request_id: 'request-1', host_id: 'host-1' },
    deviceId: 'device-1',
    channelId: 'channel-1',
    sessionId: 's1',
    attachmentRef: 'a1',
  })
  assert.deepEqual(readdirSync(dir), [])
})