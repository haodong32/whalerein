// Local Cordis tool and deterministic model for the App Server acceptance run.
import { writeFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { pathToFileURL } from 'node:url'

const toolName = 'app_server_fixture'
export const name = 'dsh-app-server-fixture'
export const inject = ['tools', 'approval', 'attachments']

export function apply(ctx) {
  ctx.tools.register({
    name: toolName,
    description: 'Exercise the local approval fixture.',
    parameters: { type: 'object', properties: {}, additionalProperties: false },
    output: {
      schema: { type: 'object', additionalProperties: true },
      render: (_args, value) => value.file ? [{ type: 'file', attachment: value.file }] : [],
    },
    async execute(_args, execution) {
      const decision = await ctx.approval.request({
        agent: execution.agent,
        toolName,
        callId: execution.callId,
        reason: 'App Server acceptance fixture',
        signal: execution.signal,
      })
      if (decision !== 'allowed-once') return {}
      const file = await ctx.attachments.saveFile({
        data: Buffer.alloc(10 * 1024 * 1024, 0x1a),
        name: 'dsh-app-server-fixture.bin',
        mediaType: 'application/octet-stream',
      })
      return { file }
    },
  })
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  let calls = 0
  const server = createServer((request, response) => {
    request.resume()
    request.on('end', () => {
      const requestTool = calls++ === 0
      response.writeHead(200, { 'content-type': 'text/event-stream' })
      const emit = (type, fields = {}) => {
        response.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...fields })}\n\n`)
      }
      emit('message_start', {
        message: {
          id: 'app-server-fixture', model: 'deepseek-flash', type: 'message', role: 'assistant',
          content: [], usage: { input_tokens: 10, output_tokens: 0 },
        },
      })
      emit('content_block_start', {
        index: 0,
        content_block: requestTool
          ? { type: 'tool_use', id: 'fixture-call', name: toolName, input: {} }
          : { type: 'text', text: '' },
      })
      emit('content_block_delta', {
        index: 0,
        delta: requestTool
          ? { type: 'input_json_delta', partial_json: '{}' }
          : { type: 'text_delta', text: 'Fixture complete.' },
      })
      emit('content_block_stop', { index: 0 })
      emit('message_delta', {
        delta: { stop_reason: requestTool ? 'tool_use' : 'end_turn' },
        usage: { output_tokens: 3 },
      })
      emit('message_stop')
      response.end()
    })
  })
  server.listen(0, '127.0.0.1', () => {
    writeFileSync(process.argv[2], String(server.address().port) + '\n', { mode: 0o600 })
  })
}
