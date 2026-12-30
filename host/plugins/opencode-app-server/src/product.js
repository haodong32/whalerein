/**
 * The OpenCode product description for the shared App Server kit.
 *
 * Everything product-neutral — the wire, the handshake, approvals and watches —
 * comes from `@whalerein/app-server-kit`. This spec names the product, the
 * derived profile identity and the method/notification policy.
 */

import { createHash } from 'node:crypto'

import { defineProduct, parseSeqCursor } from '@whalerein/app-server-kit'

import {
  BULK_METHODS, DEDUPED_METHODS, KNOWN_METHODS, PROTOCOL_PROJECTION, SERVER_VERSION, WATCH_METHODS,
} from './constants.js'

function latestSeq(params) {
  if (Number.isSafeInteger(params?.latest_seq)) return params.latest_seq
  if (Number.isSafeInteger(params?.seq)) return params.seq
  if (typeof params?.cursor === 'string') {
    try {
      const parsed = parseSeqCursor(params.cursor)
      if (parsed?.kind === 'seq') return parsed.seq
    } catch {
      return undefined
    }
    const oc = /^oc(?::|f:)(\d+):(\d+)$/.exec(params.cursor)
    if (oc) return Number(oc[2])
  }
  return undefined
}

function watchChannel(eventMethod) {
  return {
    eventMethod,
    gapMethod: 'session.gap',
    channelOf: params => params.watch_id,
    sessionOf: params => params.session_id,
    seqOf: latestSeq,
    gapParams: ({ channel, session, latestSeq: latest, reason }) => ({
      watch_id: channel,
      session_id: session,
      reason,
      ...(latest === undefined ? {} : { latest_seq: latest }),
    }),
    queuedLimit: 256,
  }
}

/**
 * Derive the durable profile identity from the canonical workspace directory:
 * `sha256("opencode\0" + profile_dir)` as lower-case hex. OpenCode has no
 * profile store, so the workspace path itself is the durable key and no
 * `run/profile-id` file is ever written.
 */
export function deriveProfileId(directory) {
  return createHash('sha256').update(`opencode\0${directory}`).digest('hex')
}

/**
 * The OpenCode `ProductSpec`.
 *
 * The runtime directory is `<root>/opencode` with only the generic
 * `WHALEREIN_APP_SERVER_RUN_DIR` override: OpenCode declares no product-specific
 * environment variable. Windows is not supported in this release (the kit's
 * Windows transport needs the DSH-branded pipe helper), so no pipe metadata is
 * declared and the plugin refuses to start there.
 */
export const OPENCODE_PRODUCT = defineProduct({
  product: 'opencode',
  displayName: 'OpenCode',
  projection: PROTOCOL_PROJECTION,
  serverVersion: SERVER_VERSION,
  runDirName: 'opencode',
  runDirEnvs: [],
  legacyRunDirs: {},
  profileId: { derive: deriveProfileId },
  knownMethods: [...KNOWN_METHODS],
  dedupedMethods: [...DEDUPED_METHODS],
  bulkMethods: [...BULK_METHODS],
  watchChannels: WATCH_METHODS.map(watchChannel),
  activityChannel: { method: 'session.activity', channelOf: params => params.watch_id },
})
