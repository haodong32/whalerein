/**
 * Stable protocol constants and error envelopes shared by every WhaleRein app
 * server. This module is product-neutral: product-specific codes arrive through
 * the product spec's `errorExtensions`.
 */

/** Public normalized protocol version carried by every handshake. */
export const PROTOCOL_VERSION = 1

/** Maximum NDJSON frame size, excluding the trailing newline. */
export const MAX_FRAME_BYTES = 8 * 1024 * 1024

/** Simultaneous client connections per server instance. */
export const MAX_CONNECTIONS = 32

/** Maximum UTF-8 byte length of a string JSON-RPC request ID. */
export const MAX_REQUEST_ID_BYTES = 256

/** Queued response/notification bytes allowed per connection. */
export const MAX_PENDING_BYTES = 2 * MAX_FRAME_BYTES

/** In-flight handler invocations allowed per connection. */
export const MAX_PENDING_REQUESTS = 64

/** Queued frames allowed per connection. */
export const MAX_QUEUED_FRAMES = 1024

/** Milliseconds a client has to complete `initialize`. */
export const DEFAULT_INIT_TIMEOUT_MS = 5000

/** Default queued-frame cap for a single watch channel. */
export const DEFAULT_WATCH_LIMIT = 256

/** JSON-RPC and normalized-protocol error codes. */
export const ERROR = Object.freeze({
  INVALID_REQUEST: -32600,
  METHOD_NOT_FOUND: -32601,
  INVALID_PARAMS: -32602,
  UNSUPPORTED_CAPABILITY: -32001,
  NOT_FOUND: -32002,
  ALREADY_RESOLVED: -32003,
  EXPIRED: -32004,
  GUARD_MISMATCH: -32005,
  VERSION_MISMATCH: -32005,
  INCARNATION_MISMATCH: -32010,
  PROTOCOL_MISMATCH: -32011,
  UNAVAILABLE: -32012,
  LIMIT_EXCEEDED: -32013,
  UNAUTHORIZED: -32014,
  RESPONSE_TOO_LARGE: -32015,
  CREATE_WORKSPACE_NOT_FOUND: -32016,
  CREATE_PRESET_NOT_FOUND: -32017,
})

/** Error carrying a JSON-RPC code and optional structured data. */
export class RpcError extends Error {
  constructor(code, message, data) {
    super(message)
    this.name = 'RpcError'
    this.code = code
    this.data = data
  }
}

/** Create an {@link RpcError}. */
export function rpcError(code, message, data) {
  return new RpcError(code, message, data)
}

/**
 * Protocol-level write methods that must carry a matching
 * `expected_incarnation_id`. Products extend this set through
 * `defineProduct({fencedMethods})`.
 */
export const FENCED_METHODS = Object.freeze(new Set([
  'session.create', 'session.fork', 'session.send', 'session.cancel',
  'session.wait', 'session.cancel_wait', 'model.select', 'queue.update',
  'approval.decide', 'question.answer', 'question.cancel', 'question.abort_answer',
]))
