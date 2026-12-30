/**
 * Product specification: the single place where a product names itself and
 * declares which protocol methods it owns. `defineProduct` validates, applies
 * defaults and freezes the spec; every other kit module only consumes it.
 */

import { ERROR, FENCED_METHODS, PROTOCOL_VERSION } from './constants.js'

const PRODUCT_MARKER = Symbol.for('@whalerein/app-server-kit/product')
const PLATFORMS = new Set(['darwin', 'linux', 'win32'])
const SEGMENT = /^[A-Za-z0-9._-]+$/
const ENV_NAME = /^[A-Za-z_][A-Za-z0-9_]*$/
const SERVER_VERSION = /^v?\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/
const ERROR_NAME = /^[A-Z][A-Z0-9_]*$/

const PRODUCT_KEYS = new Set([
  'product', 'displayName', 'projection', 'serverVersion',
  'runDirName', 'runDirEnvs', 'legacyRunDirs', 'profileId',
  'knownMethods', 'fencedMethods', 'dedupedMethods', 'bulkMethods',
  'watchChannel', 'watchChannels', 'activityChannel', 'errorExtensions',
  'pipeBase', 'pipeExecutable',
])

const CHANNEL_KEYS = new Set([
  'eventMethod', 'gapMethod', 'channelOf', 'sessionOf', 'seqOf', 'gapParams',
  'queuedLimit', 'eventParams', 'eventSeq', 'snapshotSeq', 'trimSnapshot',
])

const ACTIVITY_KEYS = new Set(['method', 'channelOf'])

/** True when `value` is a normalized spec returned by {@link defineProduct}. */
export function isProductSpec(value) {
  return Boolean(value && typeof value === 'object' && value[PRODUCT_MARKER] === true)
}

function fail(message) {
  throw new TypeError(message)
}

function text(value, name) {
  if (typeof value !== 'string' || value.length === 0) fail(`${name} must be a non-empty string`)
  return value
}

function optionalText(value, name, fallback) {
  return value === undefined ? fallback : text(value, name)
}

function methodList(value, name) {
  if (value === undefined) return Object.freeze([])
  if (!Array.isArray(value)) fail(`${name} must be an array of method names`)
  const seen = new Set()
  for (const method of value) {
    if (typeof method !== 'string' || method.length === 0) fail(`${name} entries must be non-empty strings`)
    seen.add(method)
  }
  return Object.freeze([...seen])
}

function envList(value) {
  if (value === undefined) return Object.freeze([])
  if (!Array.isArray(value)) fail('runDirEnvs must be an array of environment variable names')
  const seen = new Set()
  for (const name of value) {
    if (typeof name !== 'string' || !ENV_NAME.test(name)) fail('runDirEnvs entries must be environment variable names')
    seen.add(name)
  }
  return Object.freeze([...seen])
}

function legacyDirs(value) {
  if (value === undefined) return Object.freeze({})
  if (value === null || typeof value !== 'object' || Array.isArray(value)) {
    fail('legacyRunDirs must be an object keyed by platform')
  }
  const normalized = {}
  for (const [platform, directories] of Object.entries(value)) {
    if (!PLATFORMS.has(platform)) fail(`legacyRunDirs has an unsupported platform: ${platform}`)
    if (!Array.isArray(directories)) fail(`legacyRunDirs.${platform} must be an array of path templates`)
    normalized[platform] = Object.freeze(directories.map(directory => text(directory, `legacyRunDirs.${platform} entry`)))
  }
  return Object.freeze(normalized)
}

function profileIdSpec(value) {
  if (value === undefined) return undefined
  if (value === null || typeof value !== 'object' || Array.isArray(value)) fail('profileId must be an object')
  // Derived identity: workspace-based products compute the profile ID from the
  // canonical profile directory and keep no durable ID file. Mixing `derive`
  // with the file-backed knobs would make the effective source ambiguous.
  if (value.derive !== undefined) {
    if (typeof value.derive !== 'function') fail('profileId.derive must be a function')
    if (value.file !== undefined) fail('profileId accepts either derive or file, not both')
    if (value.validate !== undefined) fail('profileId accepts either derive or validate, not both')
    return Object.freeze({ derive: value.derive })
  }
  const normalized = {
    file: optionalText(value.file, 'profileId.file', 'run/profile-id'),
    fallbackToHash: value.fallbackToHash === undefined ? true : Boolean(value.fallbackToHash),
  }
  if (value.validate !== undefined) {
    const validate = value.validate
    if (typeof validate === 'function') normalized.validate = validate
    else if (validate instanceof RegExp) normalized.validate = new RegExp(validate.source, validate.flags)
    else if (typeof validate === 'string') normalized.validate = new RegExp(validate)
    else fail('profileId.validate must be a RegExp, pattern string or function')
  }
  return Object.freeze(normalized)
}

function errorExtensions(value) {
  if (value === undefined) return Object.freeze({})
  if (value === null || typeof value !== 'object' || Array.isArray(value)) fail('errorExtensions must be an object')
  const normalized = {}
  for (const [name, code] of Object.entries(value)) {
    if (!ERROR_NAME.test(name)) fail(`invalid error extension name: ${name}`)
    if (!Number.isInteger(code) || code >= 0) fail(`errorExtensions.${name} must be a negative integer`)
    if (Object.hasOwn(ERROR, name) && ERROR[name] !== code) {
      fail(`errorExtensions.${name} conflicts with the protocol code table`)
    }
    normalized[name] = code
  }
  return Object.freeze(normalized)
}

function functionField(value, name, fallback) {
  if (value === undefined) return fallback
  if (typeof value !== 'function') fail(`${name} must be a function`)
  return value
}

function channelDescriptor(value, name) {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) fail(`${name} must be an object`)
  for (const key of Object.keys(value)) {
    if (!CHANNEL_KEYS.has(key)) fail(`${name} has an unsupported field: ${key}`)
  }
  const queuedLimit = value.queuedLimit === undefined ? 256 : value.queuedLimit
  if (!Number.isSafeInteger(queuedLimit) || queuedLimit < 1) fail(`${name}.queuedLimit must be a positive integer`)
  return Object.freeze({
    eventMethod: text(value.eventMethod, `${name}.eventMethod`),
    gapMethod: optionalText(value.gapMethod, `${name}.gapMethod`, 'session.gap'),
    channelOf: functionField(value.channelOf, `${name}.channelOf`, params => params.watch_id),
    sessionOf: functionField(value.sessionOf, `${name}.sessionOf`, params => params.session_id),
    seqOf: functionField(value.seqOf, `${name}.seqOf`, params => params.seq),
    gapParams: functionField(value.gapParams, `${name}.gapParams`, ({ channel, session, latestSeq, reason }) => ({
      watch_id: channel,
      session_id: session,
      reason,
      latest_seq: latestSeq,
    })),
    queuedLimit,
    eventParams: functionField(value.eventParams, `${name}.eventParams`, ({ channel, session, seq, event }) => ({
      watch_id: channel,
      session_id: session,
      seq,
      event,
    })),
    eventSeq: functionField(value.eventSeq, `${name}.eventSeq`, () => undefined),
    snapshotSeq: functionField(value.snapshotSeq, `${name}.snapshotSeq`, snapshot => (
      Number.isSafeInteger(snapshot?.cursor) ? snapshot.cursor : undefined
    )),
    trimSnapshot: functionField(value.trimSnapshot, `${name}.trimSnapshot`, snapshot => ({
      ...snapshot,
      records: [],
      hasMore: true,
    })),
  })
}

function watchChannels(spec) {
  const value = spec.watchChannel ?? spec.watchChannels
  if (value === undefined || value === null) return Object.freeze([])
  if (Array.isArray(value)) {
    if (value.length === 0) return Object.freeze([])
    return Object.freeze(value.map((channel, index) => channelDescriptor(channel, `watchChannel[${index}]`)))
  }
  return Object.freeze([channelDescriptor(value, 'watchChannel')])
}

function activityChannel(value) {
  if (value === undefined) return null
  if (value === null || typeof value !== 'object' || Array.isArray(value)) fail('activityChannel must be an object')
  for (const key of Object.keys(value)) {
    if (!ACTIVITY_KEYS.has(key)) fail(`activityChannel has an unsupported field: ${key}`)
  }
  return Object.freeze({
    method: optionalText(value.method, 'activityChannel.method', 'session.activity'),
    channelOf: functionField(value.channelOf, 'activityChannel.channelOf', params => params.watch_id),
  })
}

function pipeExecutable(value) {
  if (value === undefined) return undefined
  if (typeof value === 'function') return value
  return text(value, 'pipeExecutable')
}

/**
 * Validate, normalize and freeze a product specification.
 *
 * @param {object} spec
 * @returns {Readonly<object>} the frozen, normalized spec
 */
export function defineProduct(spec) {
  if (spec === null || typeof spec !== 'object' || Array.isArray(spec)) {
    fail('defineProduct requires a product spec object')
  }
  if (isProductSpec(spec)) return spec
  for (const key of Object.keys(spec)) {
    if (!PRODUCT_KEYS.has(key)) fail(`defineProduct has an unsupported field: ${key}`)
  }
  if (spec.watchChannel !== undefined && spec.watchChannels !== undefined) {
    fail('defineProduct accepts either watchChannel or watchChannels, not both')
  }
  const product = text(spec.product, 'product')
  const displayName = text(spec.displayName, 'displayName')
  const projection = text(spec.projection, 'projection')
  const serverVersion = text(spec.serverVersion, 'serverVersion')
  if (!SERVER_VERSION.test(serverVersion)) fail('serverVersion must be a semantic version')
  const runDirName = spec.runDirName === undefined ? product : text(spec.runDirName, 'runDirName')
  if (!SEGMENT.test(runDirName) || runDirName === '.' || runDirName === '..') {
    fail('runDirName must be a single safe path segment')
  }
  const channels = watchChannels(spec)
  const extensions = errorExtensions(spec.errorExtensions)
  const fencedMethods = methodList(spec.fencedMethods, 'fencedMethods')
  const normalized = {
    protocolVersion: PROTOCOL_VERSION,
    product,
    displayName,
    projection,
    serverVersion,
    runDirName,
    runDirEnvs: envList(spec.runDirEnvs),
    legacyRunDirs: legacyDirs(spec.legacyRunDirs),
    profileId: profileIdSpec(spec.profileId),
    knownMethods: methodList(spec.knownMethods, 'knownMethods'),
    fencedMethods: Object.freeze([...new Set([...FENCED_METHODS, ...fencedMethods])]),
    dedupedMethods: methodList(spec.dedupedMethods, 'dedupedMethods'),
    bulkMethods: methodList(spec.bulkMethods, 'bulkMethods'),
    watchChannel: channels[0] ?? null,
    watchChannels: channels,
    activityChannel: activityChannel(spec.activityChannel),
    errorExtensions: extensions,
    errors: Object.freeze({ ...ERROR, ...extensions }),
    pipeBase: optionalText(spec.pipeBase, 'pipeBase', '\\\\.\\pipe\\app-server-'),
    pipeExecutable: pipeExecutable(spec.pipeExecutable),
  }
  Object.defineProperty(normalized, PRODUCT_MARKER, { value: true })
  return Object.freeze(normalized)
}

/**
 * Coerce a product argument to a normalized spec: pass-through for
 * `defineProduct` results, validation for plain objects.
 */
export function toProduct(value) {
  if (isProductSpec(value)) return value
  return defineProduct(value)
}
