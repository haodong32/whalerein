// A case-local control socket for deterministic producers. Product consumers
// observe the resulting DSH state through the shipped App Server and Rust Host.
import { createHash, randomUUID } from 'node:crypto'
import { chmodSync, realpathSync } from 'node:fs'
import { createRequire } from 'node:module'
import { createServer } from 'node:net'
import { monitorEventLoopDelay, PerformanceObserver, performance } from 'node:perf_hooks'
import { setTimeout as delay } from 'node:timers/promises'

const installed = createRequire(realpathSync(process.argv[1]))
const { createAssistantMessage, createToolResultMessage } = await import(installed.resolve('@deepseek-ai/dsh-llm'))
const { agentEvents } = await import(installed.resolve('@deepseek-ai/dsh-agent'))

export const name = 'whalerein-local-fixture'
export const inject = ['agents', 'sessions', 'attachments']

const MAX_CONTROL_BYTES = 4 * 1024 * 1024
const clock = () => process.hrtime.bigint()

function runtimeSampler(enabled) {
  if (!enabled) return { read: () => ({ available: false, reason: 'unsupported' }), close() {} }
  const loop = monitorEventLoopDelay({ resolution: 20 })
  let start = clock()
  let previous = performance.eventLoopUtilization()
  let gc = { count: 0, pause_ms: 0 }
  const observer = new PerformanceObserver(({ getEntries }) => {
    for (const entry of getEntries()) {
      gc.count++
      gc.pause_ms += entry.duration
    }
  })
  loop.enable()
  observer.observe({ entryTypes: ['gc'] })
  return {
    read() {
      const elapsed_ms = Number(clock() - start) / 1e6
      const utilization = performance.eventLoopUtilization(previous)
      const result = {
        available: true, window_ms: elapsed_ms,
        event_loop_delay_ms: {
          p50: loop.percentile(50) / 1e6, p99: loop.percentile(99) / 1e6,
          max: loop.max / 1e6, mean: Number.isFinite(loop.mean) ? loop.mean / 1e6 : 0,
        },
        utilization: utilization.utilization, gc,
      }
      start = clock()
      previous = performance.eventLoopUtilization()
      gc = { count: 0, pause_ms: 0 }
      loop.reset()
      return result
    },
    close() { observer.disconnect(); loop.disable() },
  }
}

export function apply(ctx) {
  const endpoint = process.env.WHALEREIN_FIXTURE_CONTROL
  if (!endpoint) throw new Error('Missing local fixture endpoint')
  const scheduler = new AbortController()
  const sampling = runtimeSampler(process.env.WHALEREIN_BENCH_MODE === 'trace')
  const attempts = new Map()
  const emissionTimes = new Map()
  const sockets = new Set()

  function append(agent, content) {
    return agent.session.append('assistant/message', {
      turn: agent.session.snapshotEvents().filter(event => event.type === 'turn/start').at(-1)?.data.turn ?? 0,
      step: 1, stream: [],
      message: createAssistantMessage({ content: [{ type: 'text', text: content }], source: { provider: 'deepseek', model: 'deepseek-flash' } }),
    }, { surfaceOp: 'append' })
  }
  function publish(agent, attempt, frame) {
    agentEvents(ctx, agent).emit('agent/assistant-stream', {
      frame: { attemptId: attempt.id, revision: ++attempt.revision, ...frame },
    })
  }
  function begin(agent, id) {
    const attempt = { id, revision: 0, index: 0 }
    publish(agent, attempt, { type: 'start', turn: 1, step: 1 })
    return attempt
  }
  function preview(agent, attempt, text) {
    publish(agent, attempt, { type: 'chunk', index: attempt.index++, time: Date.now(), chunk: { type: 'text-delta', index: 0, text } })
  }
  async function finish(agent, attempt, text) {
    const event = append(agent, text)
    await ctx.sessions.flush(agent.session)
    if (attempt) {
      publish(agent, attempt, {
        type: 'end', index: attempt.index,
        outcome: { kind: 'committed', eventType: 'assistant/message', seq: event.seq },
      })
    }
    return { seq: event.seq }
  }
  async function runStream(agent, { stream_id, updates, start_ms, gap_ms, final_ms, duplicate_after_ms, fault }, origin) {
    const at = ms => delay(Math.max(0, ms - Number(clock() - origin) / 1e6), undefined, { signal: scheduler.signal })
    const times = []
    emissionTimes.set(agent.session.id, times)
    if (fault === 'silent') return
    await at(0)
    const attempt = begin(agent, stream_id)
    for (const [index, text] of updates.entries()) {
      await at(start_ms + index * gap_ms)
      times.push(clock().toString())
      preview(agent, attempt, text)
    }
    if (fault === 'partial') return
    await at(final_ms)
    const text = fault === 'incorrect' ? 'incorrect final reply' : updates.join('')
    await finish(agent, attempt, text)
    if (duplicate_after_ms != null) {
      await at(final_ms + duplicate_after_ms)
      await finish(agent, null, text)
    }
  }

  async function dispatch({ method, session_id, ...params }) {
    if (method === 'bench_clock_ns') return clock().toString()
    if (method === 'bench_runtime') return sampling.read()
    const agent = ctx.agents.get(session_id)
    if (!agent) throw new Error('Unknown fixture session')
    switch (method) {
      case 'snapshot':
        return { history_events: agent.session.snapshotEvents().length }
      case 'emit':
        return finish(agent, null, 'fixture output')
      case 'preview':
        attempts.set(session_id, begin(agent, 'fixture-attempt-' + randomUUID()))
        preview(agent, attempts.get(session_id), 'x')
        return true
      case 'final': {
        const attempt = attempts.get(session_id)
        attempts.delete(session_id)
        return finish(agent, attempt, 'xy')
      }
      case 'bench_seed_history':
        for (const text of params.texts) append(agent, text)
        await ctx.sessions.flush(agent.session)
        return true
      case 'bench_attachment': {
        const { size, seed, name } = params
        if (!Number.isSafeInteger(size) || size < 1 || size > 64 * 1024 * 1024) throw new Error('Invalid fixture file size')
        const data = Buffer.alloc(size)
        for (let i = 0; i < size; i++) data[i] = (seed * 131 + i * 17 + ((i >> 8) * 7)) & 255
        const attachment = await ctx.attachments.saveFile({ data, name })
        agent.session.append('tool/result', {
          turn: 0, step: 1,
          message: createToolResultMessage({ callId: 'fixture-attachment', content: [{ type: 'file', attachment }], isError: false }),
        }, { surfaceOp: 'append' })
        await ctx.sessions.flush(agent.session)
        return { sha256: createHash('sha256').update(data).digest('hex') }
      }
      case 'bench_start': {
        const origin = clock() + BigInt(params.delay_ms) * 1_000_000n
        void runStream(agent, params, origin).catch(() => {
          if (!scheduler.signal.aborted) process.stderr.write('Fixture stream failed\n')
        })
        return (origin + BigInt(params.start_ms) * 1_000_000n).toString()
      }
      case 'bench_text_times_ns': {
        const times = emissionTimes.get(session_id) ?? []
        emissionTimes.delete(session_id)
        return times
      }
      default:
        throw new Error('Unknown fixture action')
    }
  }

  const server = createServer(socket => {
    sockets.add(socket)
    socket.on('close', () => sockets.delete(socket))
    socket.on('error', () => socket.destroy())
    socket.setTimeout(30_000, () => socket.destroy())
    let body = ''
    socket.setEncoding('utf8')
    socket.on('data', chunk => {
      body += chunk
      if (Buffer.byteLength(body) > MAX_CONTROL_BYTES) return socket.destroy()
      if (!body.endsWith('\n')) return
      socket.pause()
      Promise.resolve().then(() => dispatch(JSON.parse(body))).then(
        value => socket.end(JSON.stringify({ value }) + '\n'),
        () => socket.end('{"error":"fixture_operation_failed"}\n'),
      )
    })
  })
  server.listen(endpoint, () => chmodSync(endpoint, 0o600))
  return () => {
    scheduler.abort()
    for (const socket of sockets) socket.destroy()
    server.close()
    sampling.close()
  }
}
