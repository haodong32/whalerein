/**
 * Product-specific constants for the OpenCode v2 App Server plugin.
 *
 * The wire constants (protocol version, limits, error table) belong to the
 * shared kit; this module keeps only what is genuinely OpenCode-specific: the
 * minimum OpenCode v2 version, the product/source projections, the method
 * policy and the history limits.
 */

export { ERROR, FENCED_METHODS } from '@whalerein/app-server-kit'

/** Plugin implementation version reported as `server_version`. */
export const SERVER_VERSION = '0.1.0'

/** Minimum OpenCode v2 version supported by this plugin. */
export const MIN_OPENCODE_VERSION = '2.0.0'

/** OpenCode v2 plugin definition ID. */
export const PLUGIN_ID = 'whalerein-opencode-app-server'

/** RFC v1 normalized projection (handshake and `session.history`). */
export const PROTOCOL_PROJECTION = 'whalerein/app-server/v1'

/** Product-owned source projection used by `session.message_reply` evidence. */
export const SOURCE_PROJECTION = 'whalerein/opencode/v1'

/** Native permission requests have no timestamp; approvals live for 24 hours. */
export const PERMISSION_TTL_MS = 24 * 60 * 60 * 1000

export const DEFAULT_HISTORY_LIMIT = 100
export const MAX_HISTORY_LIMIT = 500

/** Effect scope echoed by `model.list`/`model.select`. */
export const MODEL_EFFECT_SCOPE = 'session'

/** Method-name capabilities bound by this plugin (kit adds `rpc.bulk`). */
export const IMPLEMENTED_METHODS = Object.freeze([
  'session.list',
  'session.state',
  'session.wait_state',
  'session.history',
  'session.watch',
  'session.unwatch',
  'session.watch_activity',
  'session.unwatch_activity',
  'session.create',
  'session.send',
  'session.cancel',
  'session.message_reply',
  'model.list',
  'model.read',
  'model.select',
  'approval.list',
  'approval.subscribe',
  'approval.unsubscribe',
  'approval.decide',
  'question.list',
  'question.list_stamp',
  'question.answer',
  'question.answer_admission',
  'question.cancel',
  'commands.list',
])

/** Additive `session.send` content-part capabilities advertised by this plugin. */
export const PROMPT_CAPABILITIES = Object.freeze([
  'session.send.staged_file',
  'session.send.remote_ref',
])

/**
 * Protocol v1 vocabulary known to this product. Methods that are known but not
 * bound answer `unsupported_capability`; genuinely unknown names answer
 * `method_not_found`. OpenCode v2's plugin context exposes no fork, queue,
 * attachment or blocking-wait surface, so those stay deliberately unadvertised.
 */
export const KNOWN_METHODS = Object.freeze([
  ...IMPLEMENTED_METHODS,
  'session.fork',
  'session.wait',
  'session.cancel_wait',
  'queue.read',
  'queue.update',
  'question.content',
  'question.abort_answer',
  'attachment.open',
  'attachment.pull',
  'attachment.close',
])

/** `client_request_id` idempotency is wired to `session.send` only. */
export const DEDUPED_METHODS = Object.freeze(['session.send'])

/** Methods whose result may exceed one frame and may be staged through bulk. */
export const BULK_METHODS = Object.freeze(['session.state', 'session.send', 'session.history'])

/** Notifications delivered per session watch; the transport collapses them. */
export const WATCH_METHODS = Object.freeze([
  'history.batch',
  'live.started',
  'live.delta',
  'live.reset',
  'live.ended',
  'run_phase',
  'questions.changed',
])

/** Feature flags for the handshake (`attachments` is deliberately false). */
export const FEATURES = Object.freeze({
  live_text: true,
  live_reasoning: true,
  tool_activity: true,
  conversation_notices: true,
  attachments: false,
})
