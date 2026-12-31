import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'

import { createAppServer } from '../src/server.js'

const PNG_BYTES = Buffer.from(
  '89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000a49444154789c63000100000500010d0a2db40000000049454e44ae426082',
  'hex',
)

test('opencode-app-server promotes Markdown images (standalone & table) and serves them via attachment.open/pull/close', async () => {
  const workspace = mkdtempSync(join(tmpdir(), 'wr-oc-md-img-'))
  const configDir = mkdtempSync(join(tmpdir(), 'wr-oc-cfg-'))
  const imgPath = join(workspace, 'chart.png')
  writeFileSync(imgPath, PNG_BYTES)

  const ctx = {
    app: { version: '2.1.0' },
    location: { directory: workspace },
    session: {
      list: async () => [{ id: 'ses_img', title: 'Images', directory: workspace, time: { updated: 1000 } }],
      get: async () => ({ id: 'ses_img', title: 'Images', directory: workspace, time: { updated: 1000 } }),
      context: async () => [
        {
          id: 'msg_a1',
          type: 'assistant',
          time: { created: 1000, completed: 1001 },
          content: [
            {
              type: 'text',
              text: `| A |\n| --- |\n| ![TableShot](${imgPath}) |\n\n![Solo](./chart.png)`,
            },
          ],
        },
      ],
    },
  }

  const server = await createAppServer({
    ctx,
    options: { transport: false, subscribeEvents: false, configDir },
  })

  try {
    await server.methods['session.list']({})
    const client = { signal: new AbortController().signal, cleanups: new Set() }
    const page = await server.methods['session.history']({ session_id: 'ses_img' }, client)
    assert.equal(page.messages.length, 1)
    const attachments = page.messages[0].blocks.filter(b => b.type === 'attachment')
    assert.equal(attachments.length, 2)
    assert.equal(attachments[0].name, 'TableShot')
    assert.equal(attachments[1].name, 'Solo')

    const opened = await server.methods['attachment.open']({
      session_id: 'ses_img',
      attachment_ref: {
        attachmentId: attachments[0].native.attachment_id,
        mediaType: attachments[0].native.media_type,
        bytes: attachments[0].native.bytes,
        name: attachments[0].native.name,
      },
    }, client)
    assert.equal(opened.media_type, 'image/png')
    assert.equal(opened.size, PNG_BYTES.length)

    const pulled = await server.methods['attachment.pull']({ handle: opened.handle, offset: 0 }, client)
    assert.equal(pulled.final, true)
    assert.deepEqual(Buffer.from(pulled.data_base64, 'base64'), PNG_BYTES)
    await server.methods['attachment.close']({ handle: opened.handle }, client)
  } finally {
    await server.close()
    rmSync(workspace, { recursive: true, force: true })
    rmSync(configDir, { recursive: true, force: true })
  }
})
