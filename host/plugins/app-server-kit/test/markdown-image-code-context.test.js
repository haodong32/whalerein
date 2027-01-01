import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'

import { createWorkspaceImageRegistry } from '../index.js'

// Valid 1x1 PNG; the code-context tests only care about whether a raster is promoted.
const PNG_BYTES = Buffer.from(
  '89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c4890000000a49444154789c63000100000500010d0a2db40000000049454e44ae426082',
  'hex',
)

async function promoteBody(body, sessionId = 'sess-code') {
  const workspace = mkdtempSync(join(tmpdir(), 'wr-kit-code-'))
  try {
    writeFileSync(join(workspace, 'chart.png'), PNG_BYTES)
    writeFileSync(join(workspace, 'shot.png'), PNG_BYTES)
    const registry = createWorkspaceImageRegistry()
    const original = {
      message_id: 'm-code',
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

function assertUntouched(result, label) {
  assert.equal(result.promoted, result.original, `${label}: message must be returned unchanged`)
  assert.deepEqual(result.promoted.blocks, [{ type: 'text', text: result.original.text }])
}

test('top-level indented code blocks are not split or promoted', async () => {
  const body = [
    'Here is a Markdown example you can paste:',
    '',
    '    # Report',
    '    ![chart](./chart.png)',
    '    Done.',
    '',
    'End of example.',
  ].join('\n')
  assertUntouched(await promoteBody(body), 'indented code')
})

test('blockquoted fenced code blocks are not split or promoted', async () => {
  const body = [
    '> ```markdown',
    '> ![chart](./chart.png)',
    '> ```',
    '',
    'Outside.',
  ].join('\n')
  assertUntouched(await promoteBody(body), 'quoted fence')

  const nestedQuote = [
    '> > ```markdown',
    '> > ![chart](./chart.png)',
    '> > ```',
    '>',
    '> Still quoting.',
    '',
    'Outside.',
  ].join('\n')
  assertUntouched(await promoteBody(nestedQuote), 'nested quoted fence')
})

test('quoted indented code, tab-indented code, and code inside list items are not promoted', async () => {
  const quotedIndented = [
    '>     ![chart](./chart.png)',
    '',
    'Outside.',
  ].join('\n')
  assertUntouched(await promoteBody(quotedIndented), 'blockquoted indented code')

  const tabIndented = [
    'Example:',
    '',
    '\t![chart](./chart.png)',
    '',
    'End.',
  ].join('\n')
  assertUntouched(await promoteBody(tabIndented), 'tab-indented code')

  const listIndentedCode = [
    '- Step one',
    '',
    '      ![chart](./chart.png)',
    '',
    '- Step two',
  ].join('\n')
  assertUntouched(await promoteBody(listIndentedCode), 'indented code inside list item')
})

test('real images after indented code or a quoted fence are still promoted while the code stays intact', async () => {
  const afterIndentedCode = [
    'Example:',
    '',
    '    # Report',
    '    ![chart](./chart.png)',
    '',
    '![real](./shot.png)',
    '',
    'Done.',
  ].join('\n')
  const indented = await promoteBody(afterIndentedCode)
  assert.equal(indented.attachments.length, 1)
  assert.equal(indented.attachments[0].name, 'real')
  assert.equal(indented.texts.length, 2)
  assert.match(indented.texts[0], /^Example:\n\n {4}# Report\n {4}!\[chart\]\(\.\/chart\.png\)$/)
  assert.equal(indented.texts[1], 'Done.')

  const afterQuotedFence = [
    '> ```markdown',
    '> ![chart](./chart.png)',
    '> ```',
    '',
    '![real](./shot.png)',
    '',
    'Outside.',
  ].join('\n')
  const quoted = await promoteBody(afterQuotedFence)
  assert.equal(quoted.attachments.length, 1)
  assert.equal(quoted.attachments[0].name, 'real')
  assert.equal(quoted.texts.length, 2)
  assert.equal(quoted.texts[0], '> ```markdown\n> ![chart](./chart.png)\n> ```')
  assert.equal(quoted.texts[1], 'Outside.')

  // Four spaces make a literal code line even when it looks like a fence; it
  // must not open an unclosable fence that swallows the real image after it.
  const indentedLiteralFence = [
    '    ```',
    '    ![chart](./chart.png)',
    '    ```',
    '',
    '![real](./shot.png)',
  ].join('\n')
  const literalFence = await promoteBody(indentedLiteralFence)
  assert.equal(literalFence.attachments.length, 1)
  assert.equal(literalFence.attachments[0].name, 'real')
  assert.equal(literalFence.texts.length, 1)
  assert.match(literalFence.texts[0], /!\[chart\]\(\.\/chart\.png\)/)
  assert.match(literalFence.texts[0], /```/)
})

test('nested list indentation and paragraph continuations are not mistaken for indented code', async () => {
  const nestedLists = [
    '- Outer',
    '  - Inner',
    '    ![nested](./shot.png)',
  ].join('\n')
  const nested = await promoteBody(nestedLists)
  assert.equal(nested.attachments.length, 1)
  assert.equal(nested.attachments[0].name, 'nested')
  assert.equal(nested.texts[0], '- Outer\n  - Inner')

  const orderedNested = [
    '1. Step one',
    '   - Substep',
    '     ![ordered](./shot.png)',
  ].join('\n')
  const ordered = await promoteBody(orderedNested)
  assert.equal(ordered.attachments.length, 1)
  assert.equal(ordered.attachments[0].name, 'ordered')

  const nestedAfterBlank = [
    '- Outer',
    '  - Inner',
    '',
    '    ![after-blank](./shot.png)',
  ].join('\n')
  const afterBlank = await promoteBody(nestedAfterBlank)
  assert.equal(afterBlank.attachments.length, 1)
  assert.equal(afterBlank.attachments[0].name, 'after-blank')

  const paragraphContinuation = [
    'Intro line with a trailing image on the next line',
    '    ![continued](./shot.png)',
  ].join('\n')
  const continuation = await promoteBody(paragraphContinuation)
  assert.equal(continuation.attachments.length, 1)
  assert.equal(continuation.attachments[0].name, 'continued')
})

test('blockquotes with non-image text, fences inside lists, and inline list images keep existing behavior', async () => {
  const quoteText = '> This is a blockquote\n> with **formatting** and `code`.'
  assertUntouched(await promoteBody(quoteText), 'non-image blockquote')

  const listFence = [
    '- Example:',
    '  ```markdown',
    '  ![chart](./chart.png)',
    '  ```',
    '',
    '![real](./shot.png)',
  ].join('\n')
  const fenced = await promoteBody(listFence)
  assert.equal(fenced.attachments.length, 1)
  assert.equal(fenced.attachments[0].name, 'real')
  assert.equal(fenced.texts.length, 1)
  assert.equal(fenced.texts[0], '- Example:\n  ```markdown\n  ![chart](./chart.png)\n  ```')
  assert.equal(fenced.promoted.blocks[1].type, 'attachment')

  const inlineList = await promoteBody('- Row: ![inline](./shot.png)')
  assert.equal(inlineList.attachments.length, 1)
  assert.equal(inlineList.attachments[0].name, 'inline')
  assert.equal(inlineList.texts[0], '- Row: ![inline](./shot.png)')
  assert.equal(inlineList.promoted.blocks[0].type, 'text')
  assert.equal(inlineList.promoted.blocks[1].type, 'attachment')
})

test('tilde fences, indented fences, headings, thematic breaks, and list marker spacing follow block context', async () => {
  const tildeQuote = [
    '> ~~~markdown',
    '> ![chart](./chart.png)',
    '> ~~~',
    '',
    'Outside.',
  ].join('\n')
  assertUntouched(await promoteBody(tildeQuote), 'quoted tilde fence')

  const indentedFence = [
    '  ```markdown',
    '  ![chart](./chart.png)',
    '   ```',
  ].join('\n')
  assertUntouched(await promoteBody(indentedFence), 'indented fence')

  // Thematic breaks / headings end the previous paragraph and are prose; the
  // following top-level images are real and must promote.
  const afterHeadings = [
    '# Heading',
    '![after-heading](./shot.png)',
    '',
    '---',
    '',
    '![after-rule](./shot.png)',
  ].join('\n')
  const headingResult = await promoteBody(afterHeadings)
  assert.deepEqual(
    headingResult.attachments.map(attachment => attachment.name),
    ['after-heading', 'after-rule'],
  )
  assert.deepEqual(headingResult.texts, ['# Heading', '---'])

  // An empty list item keeps the item open for its indented content.
  const emptyItem = [
    '-',
    '  ![after-empty](./shot.png)',
  ].join('\n')
  const emptyResult = await promoteBody(emptyItem)
  assert.equal(emptyResult.attachments.length, 1)
  assert.equal(emptyResult.attachments[0].name, 'after-empty')

  // Five spaces after a bullet leave four spaces of content => indented code.
  assertUntouched(await promoteBody('-     ![chart](./chart.png)'), 'code after bullet with five spaces')

  // Ordered list markers other than 1 cannot interrupt a paragraph, and the
  // indented next line is a paragraph continuation, not indented code.
  const orderedContinuation = [
    'Intro paragraph',
    '2. still the same paragraph',
    '    ![continued](./shot.png)',
  ].join('\n')
  const orderedResult = await promoteBody(orderedContinuation)
  assert.equal(orderedResult.attachments.length, 1)
  assert.equal(orderedResult.attachments[0].name, 'continued')
  assert.equal(orderedResult.texts[0], 'Intro paragraph\n2. still the same paragraph')
})
