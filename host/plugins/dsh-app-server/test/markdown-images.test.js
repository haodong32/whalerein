import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { pathToFileURL } from 'node:url'

import { createAttachments } from '../src/attachments.js'
import { ERROR } from '../src/constants.js'
import { createWorkspaceImageRegistry } from '../src/markdown-images.js'

const PNG_BYTES = Buffer.from(
  '89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000a49444154789c63000100000500010d0a2db40000000049454e44ae426082',
  'hex',
)

function makeClient() {
  return { signal: new AbortController().signal, cleanups: new Set() }
}

test('promotes standalone workspace Markdown images into attachment blocks and serves them via attachment.open/pull', async () => {
  const workspace = mkdtempSync(join(tmpdir(), 'wr-md-img-'))
  try {
    const imgPath = join(workspace, 'demo.png')
    writeFileSync(imgPath, PNG_BYTES)

    const registry = createWorkspaceImageRegistry()
    const input = [{
      message_id: 'm1',
      role: 'assistant',
      text: `![本地演示图](${imgPath})\n\n这是一张演示图。`,
      blocks: [{ type: 'text', text: `![本地演示图](${imgPath})\n\n这是一张演示图。` }],
    }]

    const [promoted] = registry.promoteMessages(input, 'sess-1', workspace)
    assert.equal(promoted.blocks.length, 2)
    assert.equal(promoted.blocks[0].type, 'attachment')
    assert.equal(promoted.blocks[0].media_type, 'image/png')
    assert.equal(promoted.blocks[0].name, '本地演示图')
    assert.equal(promoted.blocks[0].size, PNG_BYTES.length)
    assert.equal(promoted.blocks[0].available, true)
    assert.match(promoted.blocks[0].native.attachment_id, /^sha256:[a-f0-9]{64}$/)
    assert.deepEqual(promoted.blocks[1], { type: 'text', text: '这是一张演示图。' })
    assert.equal(promoted.text, '这是一张演示图。')

    // Serve the promoted attachment through attachment.open / pull / close.
    const methods = createAttachments(null, { workspaceImages: registry })
    const client = makeClient()
    const opened = await methods['attachment.open']({
      session_id: 'sess-1',
      attachment_ref: {
        attachmentId: promoted.blocks[0].native.attachment_id,
        mediaType: promoted.blocks[0].native.media_type,
        bytes: promoted.blocks[0].native.bytes,
        name: promoted.blocks[0].native.name,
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
  }
})

test('supports file:// URLs and relative paths while blocking path traversal, symlinks outside workspace, non-images, and fenced code', () => {
  const workspace = mkdtempSync(join(tmpdir(), 'wr-md-img-ws-'))
  const outside = mkdtempSync(join(tmpdir(), 'wr-md-img-out-'))
  try {
    const insidePng = join(workspace, 'chart.png')
    const outsidePng = join(outside, 'secret.png')
    const escapeLink = join(workspace, 'escape.png')
    const textFile = join(workspace, 'notes.txt')
    writeFileSync(insidePng, PNG_BYTES)
    writeFileSync(outsidePng, PNG_BYTES)
    symlinkSync(outsidePng, escapeLink)
    writeFileSync(textFile, 'not an image')

    const registry = createWorkspaceImageRegistry()
    const fileUrl = pathToFileURL(insidePng).href
    const body = [
      `![by-url](${fileUrl})`,
      '![relative](./chart.png)',
      `![outside](${outsidePng})`,
      `![symlink](${escapeLink})`,
      `![text](${textFile})`,
      '```markdown',
      '![in-fence](./chart.png)',
      '```',
    ].join('\n')

    const [promoted] = registry.promoteMessages([{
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
    assert.match(remainingText, /!\[outside\]/)
    assert.match(remainingText, /!\[symlink\]/)
    assert.match(remainingText, /!\[text\]/)
    assert.match(remainingText, /!\[in-fence\]/)
  } finally {
    rmSync(workspace, { recursive: true, force: true })
    rmSync(outside, { recursive: true, force: true })
  }
})

test('enforces cross-session isolation, content-hash integrity on mutation, budget cap, and special paths', async () => {
  const workspace = mkdtempSync(join(tmpdir(), 'wr-md-img-sec-'))
  try {
    const parenPng = join(workspace, 'shot (1).png')
    writeFileSync(parenPng, PNG_BYTES)

    const registry = createWorkspaceImageRegistry()
    const userMsg = {
      message_id: 'u1',
      role: 'user',
      text: '![user-img](<./shot (1).png>)',
      blocks: [{ type: 'text', text: '![user-img](<./shot (1).png>)' }],
    }
    const assistantMsg = {
      message_id: 'a1',
      role: 'assistant',
      text: '![Chart [v2]](<./shot (1).png>)\n![encoded](./shot%20(1).png)\n![unc](file://attacker/share/evil.png)',
      blocks: [{
        type: 'text',
        text: '![Chart [v2]](<./shot (1).png>)\n![encoded](./shot%20(1).png)\n![unc](file://attacker/share/evil.png)',
      }],
    }

    const [sameUser, promoted] = registry.promoteMessages([userMsg, assistantMsg], 'sess-a', workspace)
    assert.equal(sameUser, userMsg)
    const attachments = promoted.blocks.filter(b => b.type === 'attachment')
    assert.equal(attachments.length, 2)
    assert.equal(attachments[0].name, 'Chart [v2]')
    assert.equal(attachments[1].name, 'encoded')
    // UNC URL stays unpromoted.
    assert.match(promoted.text, /file:\/\/attacker\/share\/evil\.png/)

    // Tight byte budget prevents promotion overflow.
    const [capped] = registry.promoteMessages([assistantMsg], 'sess-a', workspace, { maxSerializedBytes: 10 })
    assert.equal(capped, assistantMsg)

    const methods = createAttachments(null, { workspaceImages: registry })
    const ref = {
      attachmentId: attachments[0].native.attachment_id,
      mediaType: 'text/plain', // Client spoofed mediaType must be overridden by verified image/png.
      bytes: attachments[0].native.bytes,
      name: attachments[0].native.name,
    }

    // Cross-session access is rejected.
    await assert.rejects(
      methods['attachment.open']({ session_id: 'sess-b', attachment_ref: ref }, makeClient()),
      { code: ERROR.NOT_FOUND },
    )

    // Verified media_type is returned on valid open.
    const opened = await methods['attachment.open']({ session_id: 'sess-a', attachment_ref: ref }, makeClient())
    assert.equal(opened.media_type, 'image/png')
    await methods['attachment.close']({ handle: opened.handle }, makeClient())

    // Mutating the file on disk invalidates the content-addressed attachment_id.
    writeFileSync(parenPng, Buffer.concat([PNG_BYTES, Buffer.from('tampered')]))
    await assert.rejects(
      methods['attachment.open']({ session_id: 'sess-a', attachment_ref: ref }, makeClient()),
      { code: ERROR.NOT_FOUND },
    )
  } finally {
    rmSync(workspace, { recursive: true, force: true })
  }
})
