// Shared constants for the WhaleRein Hub thin bridge.
//
// The bridge protocol is private to Hub and this plugin. DSH's own version is
// reported for diagnostics only; compatibility is negotiated on this protocol
// plus the exact bridge version installed by Hub.

export const BRIDGE_PROTOCOL = 1
export const BRIDGE_VERSION = '1.0.0'
export const BRIDGE_HMAC_DOMAIN = 'whalerein-hub/dsh-bridge/v1'
export const MAX_FRAME_BYTES = 256 * 1024
export const DEFAULT_APPROVAL_TTL_MS = 5 * 60 * 1000
export const RECENT_RECEIPT_LIMIT = 64

/** Operations the live plugin can prove inside this DSH composition. */
export function detectFeatures(ctx) {
  const features = []
  if (ctx?.get?.('sessionController')) {
    features.push(
      'session_list',
      'session_events',
      'session_state',
      'session_follow',
      'session_prompt',
      'session_cancel',
      'session_fork',
      'session_model_catalog',
      'session_select_model',
      'session_update_queue',
      'session_wait',
    )
  }
  if (ctx?.get?.('userQuestions')) features.push('question_answer')
  if (ctx?.get?.('approval')) features.push('approval_waterfall')
  if (ctx?.get?.('attachments')) features.push('attachments')
  return features
}