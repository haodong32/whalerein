/**
 * @whalerein/app-server-kit — public entry point.
 *
 * Product-neutral foundations for a WhaleRein local app server. Every public
 * symbol is re-exported here; deep imports into `src/` are not supported.
 */

export {
  PROTOCOL_VERSION,
  MAX_FRAME_BYTES,
  MAX_CONNECTIONS,
  MAX_REQUEST_ID_BYTES,
  DEFAULT_INIT_TIMEOUT_MS,
  DEFAULT_WATCH_LIMIT,
  ERROR,
  RpcError,
  rpcError,
  FENCED_METHODS,
} from './src/constants.js'

export { defineProduct, isProductSpec, toProduct } from './src/product.js'

export {
  runtimeDirectory,
  legacyRuntimeDirectories,
  ensurePrivateDirectory,
  isPrivateFile,
  cleanupDeadEndpoints,
} from './src/run-dir.js'

export {
  profileHash,
  loadDurableProfileId,
  parseVersion,
  compareVersions,
  assertMinimumVersion,
  createIdentity,
} from './src/identity.js'

export {
  startTransport,
  startWindowsPipe,
  encodeFrame,
  FrameDecoder,
} from './src/transport.js'

export { bulkQuota, bulkMethods } from './src/bulk.js'

export { createApprovalArbiter } from './src/arbiter.js'
export { createAttachments, normalizeMediaType } from './src/attachments.js'

export { createWatchBook, createActivityBook } from './src/watches.js'

export {
  createRequestDedupe,
  DEFAULT_DEDUPE_TTL_MS,
  DEFAULT_DEDUPE_MAX_ENTRIES,
} from './src/idempotency.js'

export { combineAndRestore } from './src/combined-signal.js'

export {
  PAGE_BUDGET,
  HISTORY_START_CURSOR,
  HISTORY_END_CURSOR,
  addressOf,
  fingerprint,
  isFingerprint,
  requiredString,
  optionalNumber,
  sessionIdOf,
  cursorFor,
  readCursor,
  seqCursor,
  parseSeqCursor,
  callSignal,
  boundedItems,
  asRpcError,
} from './src/values.js'

export {
  createWorkspaceImageRegistry,
  detectRasterMediaType,
} from './src/markdown-images.js'
