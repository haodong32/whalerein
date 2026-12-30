import assert from 'node:assert/strict'
import test from 'node:test'

import { summarizeToolArguments } from '../src/tool-summary.js'

const summary = (name, args) => summarizeToolArguments(name, args)

test('known tool categories keep their allowlisted display field', () => {
  assert.equal(summary('bash', { description: 'Run tests', command: 'cargo test' }), 'Run tests')
  assert.equal(summary('commandExecution', { command: '\n  ls -la\nsecond line' }), 'ls -la')
  assert.equal(summary('shell', { cmd: 'pwd' }), 'pwd')
  assert.equal(summary('read', { file_path: '/tmp/example.rs' }), '/tmp/example.rs')
  assert.equal(summary('write', { path: 'a/b.txt' }), 'a/b.txt')
  assert.equal(summary('grep', { pattern: 'fn main' }), 'fn main')
  assert.equal(summary('search', '{"query":"tool_summary"}'), 'tool_summary')
  assert.equal(summary('glob', { query: '*.rs' }), '*.rs')
  assert.equal(summary('webSearch', { query: 'rust tokio select' }), 'rust tokio select')
  assert.equal(summary('fileChange', { path: 'src/lib.rs (+2)' }), 'src/lib.rs (+2)')
})

test('non-allowlisted tools and unusable arguments produce no summary', () => {
  assert.equal(summary('unknown_tool', { command: 'ls' }), undefined)
  assert.equal(summary('bash', 'not-json'), undefined)
  assert.equal(summary('bash', { command: '   \n\t ' }), undefined)
  assert.equal(summary('bash', { description: '   ', command: '   ' }), undefined)
  assert.equal(summary('bash', undefined), undefined)
  assert.equal(summary('bash', null), undefined)
  assert.equal(summary('bash', ['ls']), undefined)
  assert.equal(summary('bash', 42), undefined)
  // A JSON string that parses to a non-object carries no allowlisted fields.
  for (const encoded of ['42', '"text"', 'null', '[1,2]']) {
    assert.equal(summary('bash', encoded), undefined, encoded)
  }
})

test('MCP and dynamic tool calls share the bounded keyed policy', () => {
  assert.equal(
    summary('dynamic:workspace.read', { path: 'src/main.rs', body: 'not allowlisted' }),
    'src/main.rs',
  )
  assert.equal(
    summary('dynamictoolcall', { name: 'lookup', payload: 'not allowlisted' }),
    'lookup',
  )
  assert.equal(
    summary('mcp:github/search_issues', { token: 'secret', query: 'is:open label:bug' }),
    'is:open label:bug',
  )
  // The category match runs on the trimmed lowercase name.
  assert.equal(summary(' MCP:GitHub/Search ', { query: 'is:open' }), 'is:open')
  assert.equal(summary('McpToolCall', { query: 'find me' }), 'find me')
  // First non-blank allowlisted key wins; blanks are skipped.
  assert.equal(
    summary('mcp:tool', { description: '  ', query: '', pattern: 'p', path: '/x' }),
    'p',
  )
  assert.equal(summary('mcpToolCall', { token: 'secret', password: 'hidden' }), undefined)
  assert.equal(summary('mcp:tool', { title: '  ', name: 'display' }), 'display')
})

test('summaries stay single-line, control-free and bounded to 120 characters', () => {
  assert.equal(summary('bash', { command: 'first line\nsecond line' }), 'first line')
  assert.equal(summary('bash', { command: '  padded  ' }), 'padded')
  assert.equal(summary('bash', { command: 'tab\there' }), 'tab here')
  assert.equal(summary('bash', { command: '\u0000\u001bvalue' }), 'value')
  assert.equal(summary('bash', { command: 'a'.repeat(200) }), `${'a'.repeat(120)}…`)
  const exact = 'b'.repeat(120)
  assert.equal(summary('bash', { command: exact }), exact)
  // Truncation counts Unicode scalar values, matching Rust's `chars()`.
  assert.equal(summary('bash', { command: '界'.repeat(130) }), `${'界'.repeat(120)}…`)
  // Blank after sanitizing is not a summary.
  assert.equal(summary('bash', { command: '\n\t\n' }), undefined)
  assert.equal(summary('read', { file_path: '' }), undefined)
  // Non-string values are never coerced into display text.
  assert.equal(summary('bash', { command: 42, cmd: 7 }), undefined)
  // An unused allowlisted field cannot leak raw arguments.
  assert.equal(summary('read', { content: 'secret body' }), undefined)
})
