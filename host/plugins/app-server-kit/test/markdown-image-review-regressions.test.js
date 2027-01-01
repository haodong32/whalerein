import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { performance } from 'node:perf_hooks'
import test from 'node:test'

import { createWorkspaceImageRegistry } from '../index.js'

// Valid 1x1 PNG; the code-context tests only care about whether a raster is promoted.
const PNG_BYTES = Buffer.from(
  '89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000a49444154789c63000100000500010d0a2db40000000049454e44ae426082',
  'hex',
)
// Real `cwebp -lossless` 96x64 RGBA output (VP8L header bits 0x100fc05f: alpha=1, version=0).
const WEBP_LOSSLESS_ALPHA_96x64 = Buffer.from(
  'UklGRkQAAABXRUJQVlA4TDgAAAAvX8APELmM6H8sxILJ/MG7AoiB7/8ESH0yqG3bhnH7/3KvKahA/i+QYJKm2o55hPLPby/G553/9w==',
  'base64',
)

async function promoteBody(body, { sessionId = 'sess-review', files = {} } = {}) {
  const workspace = mkdtempSync(join(tmpdir(), 'wr-kit-review-'))
  try {
    writeFileSync(join(workspace, 'chart.png'), PNG_BYTES)
    writeFileSync(join(workspace, 'shot.png'), PNG_BYTES)
    for (const [name, bytes] of Object.entries(files)) writeFileSync(join(workspace, name), bytes)
    const registry = createWorkspaceImageRegistry()
    const original = {
      message_id: 'm-review',
      role: 'assistant',
      text: body,
      blocks: [{ type: 'text', text: body }],
    }
    const [promoted] = await registry.promoteMessages([original], sessionId, workspace)
    return {
      original,
      promoted,
      attachments: promoted.blocks.filter(block => block.type === 'attachment'),
      texts: promoted.blocks.filter(block => block.type === 'text').map(block => block.text),
    }
  } finally {
    rmSync(workspace, { recursive: true, force: true })
  }
}

function vp8lHeader(width, height, { alpha = false, version = 0 } = {}) {
  const payload = Buffer.alloc(5)
  payload[0] = 0x2f
  const bits = ((width - 1) | ((height - 1) << 14) | (alpha ? 1 << 28 : 0) | (version << 29)) >>> 0
  payload.writeUInt32LE(bits, 1)
  const chunk = Buffer.concat([Buffer.from('VP8L', 'ascii'), Buffer.alloc(4), payload])
  chunk.writeUInt32LE(payload.length, 4)
  const body = Buffer.concat([Buffer.from('WEBP', 'ascii'), chunk])
  const header = Buffer.concat([Buffer.from('RIFF', 'ascii'), Buffer.alloc(4), body])
  header.writeUInt32LE(body.length, 4)
  return header
}

test('F1: blank blockquote lines end paragraphs before indented code, so only later real images promote', async () => {
  const variants = [
    ['quoted blank `>` + quoted indented code', '> Intro\n>\n>     ![chart](./chart.png)\n\n![real](./shot.png)\n'],
    ['quoted blank `> ` + quoted indented code', '> Intro\n> \n>     ![chart](./chart.png)\n\n![real](./shot.png)\n'],
    ['quoted blank `>` + top-level indented code', '> Intro\n>\n    ![chart](./chart.png)\n\n![real](./shot.png)\n'],
    ['quoted list blank `>` + top-level indented code', '> - item\n>\n    ![chart](./chart.png)\n\n![real](./shot.png)\n'],
    ['nested quote blank + nested quoted indented code', '> > Intro\n> >\n> >     ![chart](./chart.png)\n\n![real](./shot.png)\n'],
    ['list item containing quote, blank quote + indented code', '- > Intro\n  >\n      ![chart](./chart.png)\n\n![real](./shot.png)\n'],
  ]
  for (const [label, body] of variants) {
    const result = await promoteBody(body)
    assert.deepEqual(result.attachments.map(attachment => attachment.name), ['real'], label)
    assert.match(result.texts[0], /!\[chart\]\(\.\/chart\.png\)/, label)
  }
})

test('F2: list item padding is relative to the parent quote content when quote markers shift', async () => {
  // Regression: a shifted quote marker used to drop the real prose image.
  const over = '> - ```\n  > ![real](./shot.png)\n\nAfter.\n'
  const overResult = await promoteBody(over)
  assert.deepEqual(overResult.attachments.map(attachment => attachment.name), ['real'])
  assert.deepEqual(overResult.texts, ['> - ```\n  > ![real](./shot.png)', 'After.'])

  // Under-skip: fences in quoted ordered lists with varying legal quote markers.
  const underCases = [
    ['leading space on opener', ' > 1. ```\n>    ![chart](./chart.png)\n>    ```\n\nAfter.\n'],
    ['mixed nested quote markers', '> > 1. ```\n>>    ![chart](./chart.png)\n>>    ```\n\nOutside.\n'],
  ]
  for (const [label, body] of underCases) {
    const result = await promoteBody(body)
    assert.equal(result.promoted, result.original, label)
    assert.equal(result.attachments.length, 0, label)
  }

  // Uniform control: also untouched, guarding against a blanket "quoted fences"
  // skip that would hide the real regression above.
  const uniform = '> > 1. ```\n> >    ![chart](./chart.png)\n> >    ```\n\nOutside.\n'
  const uniformResult = await promoteBody(uniform)
  assert.equal(uniformResult.promoted, uniformResult.original)
})

test('F3: deep nested list plus blank lines stays bounded in work and time', async () => {
  const depth = 50000
  const blankLines = 50000
  const body = `${'- '.repeat(depth)}![x](./missing.png)\n${'\n'.repeat(blankLines)}`
  const started = performance.now()
  const result = await promoteBody(body)
  const elapsed = performance.now() - started
  // Pre-fix the quadratic container scan took ~7-11 s for this 150 KB input;
  // the capped tracker completes in well under 1 s even on a loaded CI host.
  assert.ok(elapsed < 1500, `promotion took ${elapsed.toFixed(1)}ms; expected bounded work under 1500ms`)
  assert.equal(result.attachments.length, 0)

  // Deterministic work bound: every line may visit at most the capped container
  // count (plus the single mismatch probe), independent of wall-clock jitter.
  const { createMarkdownBlockTracker, MAX_TRACKED_CONTAINERS } = await import('../src/markdown-images.js')
  assert.ok(Number.isInteger(MAX_TRACKED_CONTAINERS) && MAX_TRACKED_CONTAINERS > 0 && MAX_TRACKED_CONTAINERS <= 64)
  const tracker = createMarkdownBlockTracker()
  const lines = body.split('\n')
  for (const line of lines) tracker.consume(line)
  assert.ok(tracker.stats.containerVisits <= lines.length * (MAX_TRACKED_CONTAINERS + 1))
})

test('F4: lossless WebP alpha bit is not mistaken for the VP8L version', async () => {
  const result = await promoteBody('![alpha](./lossless-alpha.webp)', {
    files: { 'lossless-alpha.webp': WEBP_LOSSLESS_ALPHA_96x64 },
  })
  const native = result.attachments[0]?.native
  assert.ok(native)
  assert.equal(native.media_type, 'image/webp')
  assert.equal(native.width, 96)
  assert.equal(native.height, 64)

  // Synthetic alpha bit set (bit 28) is accepted; genuinely non-zero version
  // (bits 29-31) is still rejected.
  const synthetic = await promoteBody(
    '![alpha-synthetic](./alpha-synthetic.webp)\n\n![bad-version](./bad-version.webp)',
    {
      files: {
        'alpha-synthetic.webp': vp8lHeader(12, 8, { alpha: true }),
        'bad-version.webp': vp8lHeader(12, 8, { version: 1 }),
      },
    },
  )
  const alpha = synthetic.attachments.find(attachment => attachment.name === 'alpha-synthetic')
  const badVersion = synthetic.attachments.find(attachment => attachment.name === 'bad-version')
  assert.equal(alpha.native.width, 12)
  assert.equal(alpha.native.height, 8)
  assert.equal(Object.hasOwn(badVersion.native, 'width'), false)
  assert.equal(Object.hasOwn(badVersion.native, 'height'), false)
})

test('F5: CRLF fences and blank lines terminate correctly so later real images promote', async () => {
  const topLevel = '```\r\n![chart](./chart.png)\r\n```\r\n\r\n![real](./shot.png)\r\n'
  const topResult = await promoteBody(topLevel)
  assert.deepEqual(topResult.attachments.map(attachment => attachment.name), ['real'])
  assert.match(topResult.texts[0], /!\[chart\]\(\.\/chart\.png\)/)

  const quoted = '> ```markdown\r\n> ![chart](./chart.png)\r\n> ```\r\n\r\n![real](./shot.png)\r\n'
  const quotedResult = await promoteBody(quoted)
  assert.deepEqual(quotedResult.attachments.map(attachment => attachment.name), ['real'])
  assert.match(quotedResult.texts[0], /!\[chart\]\(\.\/chart\.png\)/)

  const indented = 'Example:\r\n\r\n    ![chart](./chart.png)\r\n\r\n![real](./shot.png)\r\n'
  const indentedResult = await promoteBody(indented)
  assert.deepEqual(indentedResult.attachments.map(attachment => attachment.name), ['real'])
  assert.match(indentedResult.texts[0], /!\[chart\]\(\.\/chart\.png\)/)
})

test('F6: setext === and --- underlines terminate paragraphs before indented code', async () => {
  for (const underline of ['===', '---']) {
    const body = `Title\n${underline}\n    ![chart](./chart.png)\n\n![real](./shot.png)\n`
    const result = await promoteBody(body)
    assert.deepEqual(result.attachments.map(attachment => attachment.name), ['real'], underline)
    assert.equal(result.texts[0], `Title\n${underline}\n    ![chart](./chart.png)`, underline)
  }
  const quoted = '> Title\n> ===\n>     ![chart](./chart.png)\n\n![real](./shot.png)\n'
  const quotedResult = await promoteBody(quoted)
  assert.deepEqual(quotedResult.attachments.map(attachment => attachment.name), ['real'])
  assert.match(quotedResult.texts[0], /!\[chart\]\(\.\/chart\.png\)/)
})

test('F6-negative: spaced = = = and - - are paragraph text, not setext underlines', async () => {
  // Contiguous underlines only: pulldown-cmark keeps `= = =` / `- -` as
  // paragraph prose, so the following 4-space line is a paragraph
  // continuation and its image is still promoted.
  for (const underline of ['= = =', '- -']) {
    const body = `Title\n${underline}\n    ![chart](./chart.png)\n\n![real](./shot.png)\n`
    const result = await promoteBody(body)
    assert.deepEqual(result.attachments.map(attachment => attachment.name), ['chart', 'real'], underline)
    assert.equal(result.texts[0], `Title\n${underline}`, underline)
  }
})
