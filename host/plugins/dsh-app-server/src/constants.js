import manifest from '../package.json' with { type: 'json' }

export const PROTOCOL_VERSION = manifest.dshAppServerProtocol
export const SERVER_VERSION = manifest.version
export const MIN_DSH_VERSION = '0.2.2-rc.1'
export const MAX_FRAME_BYTES = 8 * 1024 * 1024
export const MAX_CONNECTIONS = 32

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

export class RpcError extends Error {
  constructor(code, message, data) {
    super(message)
    this.code = code
    this.data = data
  }
}

export function rpcError(code, message, data) {
  return new RpcError(code, message, data)
}

export const FENCED_METHODS = new Set([
  'session.create', 'session.fork', 'session.send', 'session.cancel',
  'session.wait', 'session.cancel_wait', 'model.select', 'queue.update',
  'approval.decide', 'question.answer', 'question.cancel', 'question.abort_answer',
])
