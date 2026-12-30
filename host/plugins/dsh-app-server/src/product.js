import { fileURLToPath } from 'node:url'

import { defineProduct } from '@whalerein/app-server-kit'

import {
  DSH_BULK_METHODS, DSH_DEDUPED_METHODS, DSH_FENCED_METHODS, DSH_KNOWN_METHODS,
  ERROR, SERVER_VERSION,
} from './constants.js'

export const DSH_PROJECTION = 'whalerein/app-server/v1'

// Every RFC v1 watch notification is per-watch and collapsible under
// backpressure, so the transport can replace a backlog with one `session.gap`
// instead of dropping the connection.
function latestSeq(params) {
  if (Number.isSafeInteger(params?.latest_seq)) return params.latest_seq
  if (Number.isSafeInteger(params?.seq)) return params.seq
  const match = typeof params?.cursor === 'string' ? /^seq:(\d+)$/.exec(params.cursor) : null
  return match ? Number(match[1]) : undefined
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

export const DSH_WATCH_METHODS = Object.freeze([
  'history.batch', 'live.started', 'live.delta', 'live.reset', 'live.ended', 'run_phase',
])

/**
 * The DSH product description for the shared app-server kit.
 *
 * The run directory keeps the generic `whalerein-as` root while honouring both
 * the generic override and the DSH compatibility override. Legacy DSH
 * directories are discovery-only: the adapter already scans them, and this
 * plugin never binds a socket there.
 */
export const DSH_PRODUCT = defineProduct({
  product: 'dsh',
  displayName: 'DSH',
  projection: DSH_PROJECTION,
  serverVersion: SERVER_VERSION,
  runDirName: 'dsh',
  runDirEnvs: ['WHALEREIN_APP_SERVER_RUN_DIR', 'DSH_APP_SERVER_RUN_DIR'],
  legacyRunDirs: {
    darwin: ['~/.dsh-as'],
    linux: ['${XDG_RUNTIME_DIR:-$HOME/.cache}/dsh-as'],
    win32: ['%LOCALAPPDATA%\\dsh-app-server\\run'],
  },
  knownMethods: [...DSH_KNOWN_METHODS],
  fencedMethods: [...DSH_FENCED_METHODS],
  dedupedMethods: [...DSH_DEDUPED_METHODS],
  bulkMethods: [...DSH_BULK_METHODS],
  watchChannels: DSH_WATCH_METHODS.map(watchChannel),
  activityChannel: { method: 'session.activity', channelOf: params => params.watch_id },
  errorExtensions: {
    CREATE_WORKSPACE_NOT_FOUND: ERROR.CREATE_WORKSPACE_NOT_FOUND,
    CREATE_PRESET_NOT_FOUND: ERROR.CREATE_PRESET_NOT_FOUND,
  },
  pipeBase: '\\\\.\\pipe\\dsh-app-server-',
  pipeExecutable: ({ arch }) => fileURLToPath(new URL(`../bin/win32-${arch}/dsh-app-server-pipe.exe`, import.meta.url)),
})
