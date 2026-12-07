import { createHmac } from 'node:crypto'
import { createWriteStream } from 'node:fs'
import { writeFile } from 'node:fs/promises'
import { finished } from 'node:stream/promises'

const MAX_PENDING_BYTES = 256 * 1024
const MAX_CAPTURE_BYTES = 32 * 1024 * 1024

/** A benchmark-only outlet for actual native watch and socket boundaries. */
export function createPreviewTrace(env = process.env) {
  if (process.platform !== 'linux' || env.WHALEREIN_BENCH_MODE !== 'trace') return undefined
  const { WHALEREIN_BENCH_OUTLET: path, WHALEREIN_BENCH_RUN_ID: run,
    WHALEREIN_BENCH_CAPTURE_KEY: key, WHALEREIN_BENCH_LIFETIME: lifetime } = env
  if (!path || !run || !lifetime || !/^[0-9a-f]{64}$/i.test(key ?? '')) return undefined

  const secret = Buffer.from(key, 'hex')
  const outlet = createWriteStream(path, { flags: 'wx', mode: 0o600 })
  let failed = false
  let sequence = 0
  let size = 0
  let dropped = 0
  outlet.on('error', () => { failed = true })

  const token = (domain, raw) => createHmac('sha256', secret)
    .update('whalerein/latency-token/v1\0').update(domain).update('\0').update(raw)
    .digest('hex').slice(0, 32)

  function record(event, timestamp, data) {
    const line = JSON.stringify({
      v: 1, run, producer: 'dsh', lifetime, seq: sequence + 1,
      ts: Number(timestamp), event, data,
    }) + '\n'
    const bytes = Buffer.byteLength(line)
    if (failed || outlet.writableEnded || outlet.writableLength + bytes > MAX_PENDING_BYTES ||
        size + bytes > MAX_CAPTURE_BYTES) {
      dropped++
      return
    }
    sequence++
    size += bytes
    outlet.write(line)
  }

  return {
    received(frame) {
      const timestamp = process.hrtime.bigint()
      const chunk = frame?.chunk
      // The scripted benchmark starts each fresh watch with one start frame
      // followed by text deltas. The fixture and Host number those frames
      // from one, while DSH numbers chunks from zero.
      if (frame?.type !== 'chunk' || chunk?.type !== 'text-delta' ||
          typeof frame.attemptId !== 'string' || !/^benchmark-slot-\d+$/.test(frame.attemptId) ||
          !Number.isSafeInteger(frame.index) || frame.index < 0 ||
          !Number.isSafeInteger(chunk.index) || chunk.index < 0 || typeof chunk.text !== 'string') return undefined

      const sequence = frame.index + 2
      const data = {
        stream: token('stream', frame.attemptId),
        attempt: token('attempt', frame.attemptId),
        block: token('block', `text-${chunk.index}`),
        seq_start: sequence, seq_end: sequence,
        bytes: Buffer.byteLength(chunk.text),
        batch: token('batch', `${frame.attemptId}:${sequence}:${sequence}`),
      }
      record('dsh_callback', timestamp, { ...data, native: 'assistant-preview' })
      return timestamp => record('dsh_handoff', timestamp, data)
    },
    async close() {
      outlet.end()
      await finished(outlet).catch(() => { failed = true })
      if (dropped || failed) {
        await writeFile(`${path}.loss`, String(dropped + Number(failed)), { mode: 0o600 })
      }
    },
  }
}
