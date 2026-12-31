import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { pathToFileURL } from 'node:url'

import { createWorkspaceImageRegistry } from '@whalerein/app-server-kit'

import { createAttachments } from '../src/attachments.js'
import { ERROR } from '../src/constants.js'

const PNG_BYTES = Buffer.from(
  '89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000a49444154789c63000100000500010d0a2db40000000049454e44ae426082',
  'hex',
)

function makeClient() {
  return { signal: new AbortController().signal, cleanups: new Set() }
}

test('promotes standalone Markdown images (including sibling worktrees) and serves them via attachment.open/pull', async () => {
  const workspace = mkdtempSync(join(tmpdir(), 'wr-md-img-'))
  const sibling = mkdtempSync(join(tmpdir(), 'wr-md-img-sib-'))
  try {
    const imgPath = join(workspace, 'demo.png')
    const siblingPath = join(sibling, 'narrow.png')
    writeFileSync(imgPath, PNG_BYTES)
    writeFileSync(siblingPath, PNG_BYTES)

    const registry = createWorkspaceImageRegistry()
    const input = [{
      message_id: 'm1',
      role: 'assistant',
      text: `![本地演示图](${imgPath})\n\n![窄宽度画廊](${siblingPath})\n\n这是一张演示图。`,
      blocks: [{ type: 'text', text: `![本地演示图](${imgPath})\n\n![窄宽度画廊](${siblingPath})\n\n这是一张演示图。` }],
    }]

    const [promoted] = await registry.promoteMessages(input, 'sess-1', workspace)
    assert.equal(promoted.blocks.length, 3)
    assert.equal(promoted.blocks[0].type, 'attachment')
    assert.equal(promoted.blocks[0].media_type, 'image/png')
    assert.equal(promoted.blocks[0].name, '本地演示图')
    assert.equal(promoted.blocks[0].size, PNG_BYTES.length)
    assert.equal(promoted.blocks[0].available, true)
    assert.match(promoted.blocks[0].native.attachment_id, /^sha256:[a-f0-9]{64}$/)
    assert.equal(promoted.blocks[1].type, 'attachment')
    assert.equal(promoted.blocks[1].name, '窄宽度画廊')
    assert.deepEqual(promoted.blocks[2], { type: 'text', text: '这是一张演示图。' })
    assert.equal(promoted.text, '这是一张演示图。')

    // Serve the promoted attachment through attachment.open / pull / close.
    const methods = createAttachments(null, { workspaceImages: registry })
    const client = makeClient()
    const opened = await methods['attachment.open']({
      session_id: 'sess-1',
      attachment_ref: {
        attachmentId: promoted.blocks[1].native.attachment_id,
        mediaType: promoted.blocks[1].native.media_type,
        bytes: promoted.blocks[1].native.bytes,
        name: promoted.blocks[1].native.name,
      },
    }, client)
    assert.equal(opened.media_type, 'image/png')
    assert.equal(opened.size, PNG_BYTES.length)

    const chunk = await methods['attachment.pull']({ handle: opened.handle, offset: 0 }, client)
    assert.equal(chunk.final, true)
    assert.deepEqual(Buffer.from(chunk.data_base64, 'base64'), PNG_BYTES)
    await methods['attachment.close']({ handle: opened.handle }, client)
  } finally {
    rmSync(workspace, { recursive: true, force: true })
    rmSync(sibling, { recursive: true, force: true })
  }
})

test('blocks disguised non-images, relative symlink escapes, and fenced code while allowing verified file:// URLs', async () => {
  const workspace = mkdtempSync(join(tmpdir(), 'wr-md-img-ws-'))
  const outside = mkdtempSync(join(tmpdir(), 'wr-md-img-out-'))
  try {
    const insidePng = join(workspace, 'chart.png')
    const outsidePng = join(outside, 'secret.png')
    const escapeLink = join(workspace, 'escape.png')
    const fakePng = join(workspace, 'passwd.png')
    writeFileSync(insidePng, PNG_BYTES)
    writeFileSync(outsidePng, PNG_BYTES)
    symlinkSync(outsidePng, escapeLink)
    writeFileSync(fakePng, 'root:x:0:0:root:/root:/bin/sh')

    const registry = createWorkspaceImageRegistry()
    const fileUrl = pathToFileURL(insidePng).href
    const body = [
      `![by-url](${fileUrl})`,
      '![relative](./chart.png)',
      '![symlink](./escape.png)',
      `![fake](${fakePng})`,
      '```markdown',
      '![in-fence](./chart.png)',
      '```',
    ].join('\n')

    const [promoted] = await registry.promoteMessages([{
      message_id: 'm2',
      role: 'assistant',
      text: body,
      blocks: [{ type: 'text', text: body }],
    }], 'sess-2', workspace)

    const attachments = promoted.blocks.filter(b => b.type === 'attachment')
    assert.equal(attachments.length, 2)
    assert.equal(attachments[0].name, 'by-url')
    assert.equal(attachments[1].name, 'relative')

    const remainingText = promoted.blocks
      .filter(b => b.type === 'text')
      .map(b => b.text)
      .join('\n')
    assert.match(remainingText, /!\[symlink\]/)
    assert.match(remainingText, /!\[fake\]/)
    assert.match(remainingText, /!\[in-fence\]/)
  } finally {
    rmSync(workspace, { recursive: true, force: true })
    rmSync(outside, { recursive: true, force: true })
  }
})

test('enforces cross-session isolation, content-hash integrity on mutation, and budget cap in attachment.open', async () => {
  const workspace = mkdtempSync(join(tmpdir(), 'wr-md-img-sec-'))
  try {
    const parenPng = join(workspace, 'shot (1).png')
    writeFileSync(parenPng, PNG_BYTES)

    const registry = createWorkspaceImageRegistry()
    const assistantMsg = {
      message_id: 'a1',
      role: 'assistant',
      text: '![Chart [v2]](<./shot (1).png>)\n![unc](file://attacker/share/evil.png)',
      blocks: [{
        type: 'text',
        text: '![Chart [v2]](<./shot (1).png>)\n![unc](file://attacker/share/evil.png)',
      }],
    }

    const [promoted] = await registry.promoteMessages([assistantMsg], 'sess-a', workspace)
    const attachments = promoted.blocks.filter(b => b.type === 'attachment')
    assert.equal(attachments.length, 1)
    assert.equal(attachments[0].name, 'Chart [v2]')
    assert.match(promoted.text, /file:\/\/attacker\/share\/evil\.png/)

    const methods = createAttachments(null, { workspaceImages: registry })
    const ref = {
      attachmentId: attachments[0].native.attachment_id,
      mediaType: 'text/plain',
      bytes: attachments[0].native.bytes,
      name: attachments[0].native.name,
    }

    await assert.rejects(
      methods['attachment.open']({ session_id: 'sess-b', attachment_ref: ref }, makeClient()),
      { code: ERROR.NOT_FOUND },
    )

    const opened = await methods['attachment.open']({ session_id: 'sess-a', attachment_ref: ref }, makeClient())
    assert.equal(opened.media_type, 'image/png')
    await methods['attachment.close']({ handle: opened.handle }, makeClient())

    writeFileSync(parenPng, Buffer.concat([PNG_BYTES, Buffer.from('tampered')]))
    await assert.rejects(
      methods['attachment.open']({ session_id: 'sess-a', attachment_ref: ref }, makeClient()),
      { code: ERROR.NOT_FOUND },
    )
  } finally {
    rmSync(workspace, { recursive: true, force: true })
  }
})

test('session.watch promotes Markdown images inside live history.batch notifications', async () => {
  const { createSessionWatches } = await import('../src/session-watches.js')
  const workspace = mkdtempSync(join(tmpdir(), 'wr-dsh-watch-img-'))
  try {
    const imgPath = join(workspace, 'live.png')
    writeFileSync(imgPath, PNG_BYTES)

    const registry = createWorkspaceImageRegistry()
    const controller = {
      follow() {
        return (async function* () {
          yield { type: 'snapshot', cursor: 1, revision: 1, status: 'idle', records: [] }
          yield {
            type: 'event',
            event: {
              seq: 2,
              type: 'assistant/message',
              timestamp: 1000,
              data: {
                message: {
                  id: 'msg-live-1',
                  content: [{ type: 'text', text: `![实时截图](${imgPath})\n\n已生成。` }],
                },
              },
            },
          }
        })()
      },
    }

    const watches = createSessionWatches(controller, null, {
      workspaceImages: registry,
      resolveSessionWorkspace: async () => workspace,
    })

    const notices = []
    const done = Promise.withResolvers()
    const client = {
      signal: new AbortController().signal,
      cleanups: new Set(),
      notify(method, params) {
        notices.push({ method, params })
        if (method === 'session.gap' && params.reason === 'native_watch_closed') done.resolve()
      },
    }

    await watches.watch({ session_id: 'sess-live' }, client)
    await done.promise

    const batches = notices.filter(n => n.method === 'history.batch' && n.params.messages.length > 0)
    assert.equal(batches.length, 1)
    const msg = batches[0].params.messages[0]
    assert.equal(msg.blocks[0].type, 'attachment')
    assert.equal(msg.blocks[0].name, '实时截图')
    assert.equal(msg.blocks[0].media_type, 'image/png')
    assert.deepEqual(msg.blocks[1], { type: 'text', text: '已生成。' })
  } finally {
    rmSync(workspace, { recursive: true, force: true })
  }
})
