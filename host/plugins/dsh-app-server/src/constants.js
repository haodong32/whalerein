import manifest from '../package.json' with { type: 'json' }

// The plugin speaks the shared App Server protocol; the kit owns the wire
// constants and the protocol code table. DSH keeps only the product-specific
// values (minimum native DSH version and its method policy) here.
export {
  ERROR, FENCED_METHODS, MAX_CONNECTIONS, MAX_FRAME_BYTES, PROTOCOL_VERSION,
  RpcError, rpcError,
} from '@whalerein/app-server-kit'

export const SERVER_VERSION = manifest.version
export const MIN_DSH_VERSION = '0.2.2-rc.1'

// Methods known to the protocol but not necessarily bound in a profile. A call
// to a known-but-unbound method is `unsupported_capability`; an unknown one is
// `method_not_found`.
export const DSH_KNOWN_METHODS = new Set([
  'session.list', 'session.state', 'session.history', 'session.watch', 'session.unwatch',
  'session.watch_activity', 'session.unwatch_activity',
  'session.wait_state', 'session.message_reply', 'model.list', 'model.read', 'queue.read',
  'approval.list', 'approval.subscribe', 'approval.unsubscribe', 'question.list',
  'question.content', 'attachment.open', 'attachment.pull', 'attachment.close',
  'session.create', 'session.fork', 'session.send', 'session.cancel', 'session.wait',
  'session.cancel_wait', 'model.select', 'queue.update', 'approval.decide',
  'question.answer', 'question.cancel', 'question.abort_answer',
  'commands.list',
])

// Every mutating method requires `expected_incarnation_id`; the kit transport
// rejects a missing or stale incarnation before the native write runs.
export const DSH_FENCED_METHODS = new Set([
  'session.create', 'session.fork', 'session.send', 'session.cancel',
  'session.wait', 'session.cancel_wait', 'model.select', 'queue.update',
  'approval.decide', 'question.answer', 'question.cancel', 'question.abort_answer',
])

// `client_request_id` dedupe is wired to `session.send` only in protocol v1:
// the accepted result is replayable, while uncertain native outcomes are not.
export const DSH_DEDUPED_METHODS = new Set(['session.send'])

// Bulk staging is only meaningful for methods whose result can exceed a frame.
export const DSH_BULK_METHODS = new Set([
  'session.state', 'session.send', 'queue.read', 'queue.update',
])
