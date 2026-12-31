import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { pathToFileURL } from 'node:url'

import { createWorkspaceImageRegistry, detectRasterMediaType } from '../index.js'

const PNG_BYTES = Buffer.from(
  '89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000a49444154789c63000100000500010d0a2db40000000049454e44ae426082',
  'hex',
)
const JPEG_BYTES = Buffer.from('ffd8ffe000104a46494600010101004800480000ffd9', 'hex')
const GIF_BYTES = Buffer.from('47494638396101000100800000000000ffffff21f90401000000002c00000000010001000002024401003b', 'hex')
const WEBP_BYTES = Buffer.from('524946461a00000057454250565038200e0000003001009d012a0100010000000000', 'hex')

test('detectRasterMediaType recognizes real raster headers and rejects disguised text/SVG', () => {
  assert.equal(detectRasterMediaType(PNG_BYTES), 'image/png')
  assert.equal(detectRasterMediaType(JPEG_BYTES), 'image/jpeg')
  assert.equal(detectRasterMediaType(GIF_BYTES), 'image/gif')
  assert.equal(detectRasterMediaType(WEBP_BYTES), 'image/webp')
  assert.equal(detectRasterMediaType(Buffer.from('<svg xmlns="http://www.w3.org/2000/svg"></svg>')), null)
  assert.equal(detectRasterMediaType(Buffer.from('SECRET_KEY=1234567890')), null)
})

test('asynchronously promotes workspace, sibling-worktree, and file:// raster images while blocking disguised non-images and relative traversal', async () => {
  const workspace = mkdtempSync(join(tmpdir(), 'wr-kit-ws-'))
  const siblingWorktree = mkdtempSync(join(tmpdir(), 'wr-kit-sib-'))
  try {
    const insidePng = join(workspace, 'shot (1).png')
    const siblingPng = join(siblingWorktree, 'two-narrow.png')
    const disguisedPng = join(workspace, 'fake.png')
    const escapeLink = join(workspace, 'escape.png')
    writeFileSync(insidePng, PNG_BYTES)
    writeFileSync(siblingPng, PNG_BYTES)
    writeFileSync(disguisedPng, 'API_SECRET=not-actually-a-png')
    symlinkSync(siblingPng, escapeLink)

    const registry = createWorkspaceImageRegistry()
    const body = [
      '![relative](<./shot (1).png>)',
      `![sibling](${siblingPng})`,
      `![file-url](${pathToFileURL(siblingPng).href})`,
      '![disguised](./fake.png)',
      '![rel-escape](./escape.png)',
      '![unc](file://attacker/share/evil.png)',
      '```markdown',
      '![in-fence](./shot%20(1).png)',
      '```',
    ].join('\n')

    const [promoted] = await registry.promoteMessages([{
      message_id: 'm1',
      role: 'assistant',
      text: body,
      blocks: [{ type: 'text', text: body }],
    }], 'sess-1', workspace)

    const attachments = promoted.blocks.filter(b => b.type === 'attachment')
    assert.equal(attachments.length, 3)
    assert.equal(attachments[0].name, 'relative')
    assert.equal(attachments[1].name, 'sibling')
    assert.equal(attachments[2].name, 'file-url')
    assert.equal(attachments[1].media_type, 'image/png')

    // Disguised .png, relative symlink escape, UNC URL, and fenced code stay unpromoted.
    assert.match(promoted.text, /!\[disguised\]/)
    assert.match(promoted.text, /!\[rel-escape\]/)
    assert.match(promoted.text, /!\[unc\]/)
    assert.match(promoted.text, /!\[in-fence\]/)

    // Valid read returns verified bytes; cross-session lookup returns null; disk mutation fails closed.
    const read = await registry.readImage('sess-1', attachments[1].native.attachment_id)
    assert.deepEqual(read.data, PNG_BYTES)
    assert.equal(registry.lookup('sess-2', attachments[1].native.attachment_id), null)

    writeFileSync(siblingPng, Buffer.concat([PNG_BYTES, Buffer.from('mutated')]))
    await assert.rejects(
      registry.readImage('sess-1', attachments[1].native.attachment_id),
      { code: 'ENOENT' },
    )
  } finally {
    rmSync(workspace, { recursive: true, force: true })
    rmSync(siblingWorktree, { recursive: true, force: true })
  }
})

test('promotes Markdown table-cell images as a gallery after the table while skipping inline code spans', async () => {
  const workspace = mkdtempSync(join(tmpdir(), 'wr-kit-table-'))
  try {
    const aPath = join(workspace, 'mixed.png')
    const bPath = join(workspace, 'images-only.png')
    writeFileSync(aPath, PNG_BYTES)
    writeFileSync(bPath, PNG_BYTES)

    const body = [
      '组件 golden：',
      '',
      '| 图文混合 | 纯图片 |',
      '| --- | --- |',
      `| ![mixed](${aPath}) | ![images-only](${bPath}) |`,
      '',
      '示例语法：`![ignored](./mixed.png)` 不应被提升。',
      '- 列表行：![inline](./mixed.png)',
    ].join('\n')

    const registry = createWorkspaceImageRegistry()
    const [promoted] = await registry.promoteMessages([{
      message_id: 'm-table',
      role: 'assistant',
      text: body,
      blocks: [{ type: 'text', text: body }],
    }], 'sess-table', workspace)

    // Table stays intact in block 0, followed by its two promoted images, then prose + inline image.
    assert.equal(promoted.blocks[0].type, 'text')
    assert.match(promoted.blocks[0].text, /\| 图文混合 \| 纯图片 \|/)
    assert.match(promoted.blocks[0].text, /\| !\[mixed\]/)
    assert.equal(promoted.blocks[1].type, 'attachment')
    assert.equal(promoted.blocks[1].name, 'mixed')
    assert.equal(promoted.blocks[2].type, 'attachment')
    assert.equal(promoted.blocks[2].name, 'images-only')
    assert.equal(promoted.blocks[3].type, 'text')
    assert.match(promoted.blocks[3].text, /`!\[ignored\]\(\.\/mixed\.png\)`/)
    assert.equal(promoted.blocks[4].type, 'attachment')
    assert.equal(promoted.blocks[4].name, 'inline')
    assert.equal(promoted.blocks.length, 5)
  } finally {
    rmSync(workspace, { recursive: true, force: true })
  }
})

test('supports ~/ paths, no-leading-pipe GFM tables, and HTML <img> tags while skipping code spans', async () => {
  const { homedir } = await import('node:os')
  const homeTmp = mkdtempSync(join(homedir(), '.wr-kit-home-img-'))
  try {
    const imgPath = join(homeTmp, 'shot.png')
    writeFileSync(imgPath, PNG_BYTES)
    const tildePath = `~/${homeTmp.slice(homedir().length + 1)}/shot.png`

    const body = [
      'A | B',
      '--- | ---',
      `![from-tilde](${tildePath}) | <img src="${imgPath}" alt="HtmlInTable" width="240" />`,
      '',
      `<img src="${imgPath}" alt="SoloHtml" width="320">`,
      '示例：`<img src="' + imgPath + '" alt="InCode">` 不应被提升。',
    ].join('\n')

    const registry = createWorkspaceImageRegistry()
    const [promoted] = await registry.promoteMessages([{
      message_id: 'm-edge',
      role: 'assistant',
      text: body,
      blocks: [{ type: 'text', text: body }],
    }], 'sess-edge', null)

    const attachments = promoted.blocks.filter(b => b.type === 'attachment')
    assert.equal(attachments.length, 3)
    assert.equal(attachments[0].name, 'from-tilde')
    assert.equal(attachments[1].name, 'HtmlInTable')
    assert.equal(attachments[2].name, 'SoloHtml')
    // Table stays intact in block 0, followed immediately by the 2 table attachments.
    assert.equal(promoted.blocks[0].type, 'text')
    assert.match(promoted.blocks[0].text, /A \| B\n--- \| ---/)
    assert.equal(promoted.blocks[1].type, 'attachment')
    assert.equal(promoted.blocks[2].type, 'attachment')
    assert.equal(promoted.blocks[3].type, 'attachment')
    assert.equal(promoted.blocks[4].type, 'text')
    assert.match(promoted.blocks[4].text, /InCode/)
  } finally {
    rmSync(homeTmp, { recursive: true, force: true })
  }
})
