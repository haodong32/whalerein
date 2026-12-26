import { HubBridgeError } from './bridge.types';
import type {
  AgentIncarnation,
  AppServerState,
  BuildInfo,
  ChannelState,
  CloudEnvironment,
  CloudState,
  CodexConnection,
  DiagnosticsEndpoint,
  DshAppServerHealth,
  EnrollResult,
  EnrollStep,
  EnrollStepId,
  EnrollStepStatus,
  EnrollUriInfo,
  ErrorLayer,
  OwnerSnapshot,
  PairingInfo,
  PairingState,
  PairingStatus,
  RecentError,
  RuntimeSnapshot,
  ServiceSettings,
  SignInView,
  SnapshotChannel,
  SnapshotCloud,
  SnapshotSource,
  SnapshotSourceState,
  SnapshotWatch,
  SourceControl,
  SourceControlStatus,
  StandaloneServerInfo,
  WatchState
} from './bridge.types';

const SECRET_PATTERNS: Array<[RegExp, string]> = [
  [/-----BEGIN [^-]{1,80}-----[\s\S]*?-----END [^-]{1,80}-----/g, '[redacted secret]'],
  [/\b(?:https?|wss?|wss?):\/\/[^\s"'<>]+/gi, '[redacted endpoint]'],
  [
    /\b(?:[A-Za-z0-9]+[_-]){0,3}[A-Za-z0-9]*(?:authorization|cookie)\s*[=:]\s*(?:"(?:[^"\\\r\n]|\\.)*"|'(?:[^'\\\r\n]|\\.)*'|[^\r\n]+)/gi,
    '[redacted credential]'
  ],
  [/\bBearer\s+[A-Za-z0-9._~+/=-]+/gi, '[redacted credential]'],
  [
    /(["']?)\b(?:[A-Za-z0-9]+[_-]){0,3}[A-Za-z0-9]*(?:password|passwd|pwd|passphrase|secret|token|credentials?|authorization|cookie|(?:api|private|access|secret)[_-]?key|apikey)\b\1\s*[=:]\s*(?:"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|\[[^\]]*\]|[^\s,;)}]+)/gi,
    '[redacted credential]'
  ],
  [/\b(?:sk|pk|rk|tok|pat)[-_][A-Za-z0-9_-]{6,}\b/gi, '[redacted credential]'],
  [/\b[A-Za-z]:\\[^\s"'<>]+/g, '[redacted path]'],
  [/(^|[\s("'=])\/(?:[^\s"'<>]+)/g, '$1[redacted path]'],
  [/\b[^\s"'<>]*\.(?:sock|socket|pem|key)\b/gi, '[redacted path]'],
  [/\b(?:localhost|(?:\d{1,3}\.){3}\d{1,3})(?::\d+)?\b/gi, '[redacted endpoint]']
];

// Diagnostics steps explain transport failures ("certificate for 192.168.1.10
// is not trusted"), so their display-safe text may name an endpoint. Credential
// material may still never cross the boundary, so only the secret patterns are
// applied here; the endpoint/path patterns are deliberately left out.
const [
  PEM_SECRET_PATTERN,
  ,
  AUTHORIZATION_SECRET_PATTERN,
  BEARER_SECRET_PATTERN,
  KEY_VALUE_SECRET_PATTERN,
  TOKEN_PREFIX_SECRET_PATTERN
] = SECRET_PATTERNS;
const DIAGNOSTIC_SECRET_PATTERNS: Array<[RegExp, string]> = [
  PEM_SECRET_PATTERN,
  AUTHORIZATION_SECRET_PATTERN,
  BEARER_SECRET_PATTERN,
  KEY_VALUE_SECRET_PATTERN,
  TOKEN_PREFIX_SECRET_PATTERN
];

/**
 * Removes transport details that must never reach a WebView. Display-safe projections
 * are still passed through this boundary so a buggy source cannot leak a path or secret.
 */
function redact(value: string): string {
  let result = value;
  for (const [pattern, replacement] of SECRET_PATTERNS)
    result = result.replace(pattern, replacement);
  return result;
}

/**
 * Truncate to a number of Unicode scalar values, matching the backend's
 * character limits and never leaving half of a surrogate pair behind.
 */
function truncateCharacters(value: string, limit: number): string {
  const characters = Array.from(value);
  return characters.length <= limit ? value : characters.slice(0, limit).join('');
}

export function safeText(value: unknown, limit = 120): string {
  if (typeof value !== 'string') return '';
  return truncateCharacters(redact(value).replace(/\s+/g, ' ').trim(), limit);
}

export function safeDetail(error: unknown): string {
  const raw =
    error instanceof Error
      ? error.message
      : typeof error === 'string'
        ? error
        : error && typeof error === 'object' && 'message' in error
          ? String((error as { message: unknown }).message)
          : '';
  return safeText(raw, 180) || 'The WhaleRein Hub service did not complete the request.';
}

/**
 * Display-safe text for one enrollment diagnostic step. Rust supplies
 * human-readable, endpoint-bearing copy; only credential material is stripped
 * here so a buggy source cannot surface an enrollment or admin token.
 */
export function safeStepMessage(value: unknown, limit = 240): string {
  if (typeof value !== 'string') return '';
  let result = value;
  for (const [pattern, replacement] of DIAGNOSTIC_SECRET_PATTERNS)
    result = result.replace(pattern, replacement);
  return truncateCharacters(result.replace(/\s+/g, ' ').trim(), limit);
}

const CLOUD_ENVIRONMENTS = new Set<CloudEnvironment>(['local', 'staging', 'production']);
const CLOUD_STATES = new Set<CloudState>([
  'disabled',
  'connecting',
  'ready',
  'degraded',
  'stopped'
]);
const SOURCE_STATES = new Set<SnapshotSourceState>([
  'attached',
  'connecting',
  'offline',
  'failed',
  'stale'
]);
const SOURCE_CONTROL_STATUSES = new Set<SourceControlStatus>([
  'ready',
  'off',
  'notRunning',
  'needsSetup',
  'needsRestart',
  'unsupported',
  'identityUnstable',
  'error'
]);
const CHANNEL_STATES = new Set<ChannelState>(['open', 'closing', 'closed', 'failed']);
const WATCH_STATES = new Set<WatchState>(['active', 'replaced', 'closed', 'failed']);
const ERROR_LAYERS = new Set<ErrorLayer>([
  'runtime',
  'store',
  'cloud',
  'adapter',
  'router',
  'transport',
  'health',
  'observe',
  'other'
]);
export const PAIRING_STATES = new Set<PairingState>([
  'idle',
  'waiting',
  'paired',
  'expired',
  'error'
]);
const SIGN_IN_STATES = new Set<SignInView['state']>([
  'idle',
  'waiting',
  'signedIn',
  'expired',
  'error'
]);
const ENROLL_STEP_IDS = new Set<EnrollStepId>(['transport', 'token', 'ws']);
const ENROLL_STEP_STATUSES = new Set<EnrollStepStatus>(['ok', 'failed', 'skipped']);
const HOST_OR_DEVICE_ID_LIMIT = 200;
const KEY_ID_LIMIT = 128;
// Snapshots from the runtime use snake_case. Some bridge producers already
// project them to camelCase; keep the wire field authoritative when both exist.
function pick(value: Record<string, unknown>, ...names: string[]): unknown {
  for (const name of names) if (name in value) return value[name];
  return undefined;
}

export function count(value: unknown, limit = 1_000_000): number {
  const number = Number(value);
  if (!Number.isFinite(number) || number < 0) return 0;
  return Math.min(limit, Math.trunc(number));
}

/** Largest timestamp a JavaScript Date can represent without becoming invalid. */
const MAX_TIMESTAMP_MS = 8_640_000_000_000_000;

export function timestamp(value: unknown): number | null {
  const number = Number(value);
  if (!Number.isFinite(number) || number <= 0 || number > MAX_TIMESTAMP_MS) return null;
  return Math.trunc(number);
}

const URL_AUTHORITY = /^[a-z][a-z0-9+.-]*:\/\/([^/?#]*)/i;

// Rust's shared endpoint grammar rejects characters for which
// `char::is_control()` (Unicode Cc: C0, DEL and C1) or `char::is_whitespace()`
// (Unicode White_Space) is true, and trims the latter at the edges. JavaScript's
// `\s` and `String.prototype.trim()` differ from that set in both directions
// (they match U+FEFF but not U+0085/C1 controls), so the projections use the
// Rust classes explicitly.
const RUST_WHITESPACE = /\p{White_Space}/u;
const RUST_CONTROL = /[\u0000-\u001f\u007f-\u009f]/;

/**
 * Trim only Unicode White_Space, matching Rust `str::trim`; JavaScript
 * `String.prototype.trim` also trims U+FEFF and misses U+0085/C1 whitespace.
 * The browser mock shares this helper so its enrollment parser trims alike.
 */
export function trimRustWhitespace(value: string): string {
  return value.replace(/^\p{White_Space}+/u, '').replace(/\p{White_Space}+$/u, '');
}

function hasRustControlOrWhitespace(value: string): boolean {
  return RUST_CONTROL.test(value) || RUST_WHITESPACE.test(value);
}

// The desktop Host bounds opener and Standalone access-origin URLs to 2048
// UTF-8 bytes (`MAX_ENDPOINT_URL_BYTES` in crates/endpoint). Both projections
// count the same bytes, never JavaScript's UTF-16 code units, so a multi-byte
// host cannot pass one side and fail the other.
const MAX_URL_BYTES = 2048;
const UTF8 = new TextEncoder();

function exceedsUrlByteLimit(value: string): boolean {
  return UTF8.encode(value).length > MAX_URL_BYTES;
}

function hasExplicitAuthority(value: string): boolean {
  const authority = URL_AUTHORITY.exec(value)?.[1];
  if (!authority || authority.startsWith(':')) return false;
  return !authority.includes('\\') && !hasRustControlOrWhitespace(authority);
}

/**
 * Whether the raw authority spells an empty port (`host:`).
 *
 * Rust's shared endpoint grammar rejects that spelling explicitly because
 * WHATWG `new URL` would silently drop the colon and treat it as the scheme's
 * default port, so the desktop projections must reject it before parsing too.
 * A bracketed IPv6 host without a port ends in `]`, not `:`.
 */
function hasEmptyPort(value: string): boolean {
  const authority = URL_AUTHORITY.exec(value)?.[1];
  return authority !== undefined && authority.endsWith(':');
}

function safeHttpUrl(raw: unknown): string {
  if (typeof raw !== 'string') return '';
  const value = trimRustWhitespace(raw);
  // Rust's external-URL validator bounds the trimmed value in UTF-8 bytes, so
  // a long non-ASCII path can exceed 2048 bytes while staying below 2048
  // JavaScript UTF-16 code units.
  if (!value || exceedsUrlByteLimit(value)) return '';
  // Reject literal whitespace and control characters before WHATWG parsing
  // can drop or percent-encode them, using the same Unicode categories as
  // Rust's external-URL validator (`char::is_control`/`char::is_whitespace`).
  if (hasRustControlOrWhitespace(value)) return '';
  // `new URL('https:///path')` treats `path` as the host; require the raw
  // authority to be present before parsing so both runtimes agree.
  if (!hasExplicitAuthority(value)) return '';
  if (hasEmptyPort(value)) return '';
  try {
    const url = new URL(value);
    if (
      (url.protocol === 'https:' || (url.protocol === 'http:' && url.hostname === '127.0.0.1')) &&
      !url.username &&
      !url.password &&
      (url.port === '' || isRelayPort(url.port))
    )
      return url.toString();
  } catch {
    // An unusable sign-in URL is dropped instead of rendered.
  }
  return '';
}

/**
 * A display-safe absolute `http(s)` origin: no credentials, path, query or
 * fragment. The self-hosted server is named by this value in copy, so it must
 * round-trip through the same normalization the Rust validator applies.
 */
export function safeOrigin(raw: unknown): string {
  if (typeof raw !== 'string') return '';
  const value = trimRustWhitespace(raw);
  // `validate_access_origin` applies the same 2048 UTF-8-byte bound to the
  // trimmed raw value; `value.length` would count UTF-16 code units and accept
  // a multi-byte host that Rust refuses.
  if (!value || exceedsUrlByteLimit(value)) return '';
  if (hasRustControlOrWhitespace(value)) return '';
  if (!hasExplicitAuthority(value)) return '';
  if (hasEmptyPort(value)) return '';
  // A present-but-empty query (`https://host?`) or fragment (`https://host#`)
  // has `url.search === ''` / `url.hash === ''`, so the WHATWG fields below
  // cannot distinguish it from an absent one. Rust's origin validator rejects
  // any query or fragment, including the empty spelling, so check the raw
  // spelling explicitly.
  if (value.includes('?') || value.includes('#')) return '';
  try {
    const url = new URL(value);
    if (url.protocol !== 'http:' && url.protocol !== 'https:') return '';
    if (url.username || url.password) return '';
    if (url.pathname !== '' && url.pathname !== '/') return '';
    // An explicit port 0 is a distinct value to `new URL` and is refused by
    // Rust's origin validator; only a real service port (or the scheme
    // default, which `new URL` strips) is displayable.
    if (url.port !== '' && !isRelayPort(url.port)) return '';
    return `${url.protocol}//${url.host}`;
  } catch {
    return '';
  }
}

const RELAY_ADDRESS = /^(\[[^\]]+\]|[^:]+):(\d{1,5})$/;

function isRelayHost(host: string): boolean {
  if (/^[a-z0-9.-]+$/i.test(host)) return true;
  if (!/^\[[0-9a-f:.]+\]$/i.test(host)) return false;
  try {
    new URL(`http://${host}`);
    return true;
  } catch {
    return false;
  }
}

function isRelayPort(port: string): boolean {
  if (!/^\d{1,5}$/.test(port)) return false;
  const value = Number(port);
  return value >= 1 && value <= 65535;
}

// Plaintext ws:// mirrors the plain-HTTP rule: only the IPv4 loopback range
// (127.0.0.0/8) and the localhost/[::1] aliases may be named, so a relay
// credential and message frames never cross a network in the clear.
function isPlaintextRelayHost(hostname: string): boolean {
  if (hostname === 'localhost' || hostname === '[::1]') return true;
  const match = /^127\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(hostname);
  return match !== null && match.slice(1).every((part) => Number(part) <= 255);
}

export function isRelayAddress(value: string): boolean {
  const text = trimRustWhitespace(value);
  if (!text) return false;
  // The desktop Host's WebSocket parser rejects controls/whitespace across the
  // whole value (not only the authority); WHATWG `new URL` would otherwise
  // silently strip tabs/newlines or percent-encode spaces in a relay path.
  if (hasRustControlOrWhitespace(text)) return false;
  if (text.includes('://')) {
    if (!hasExplicitAuthority(text)) return false;
    if (hasEmptyPort(text)) return false;
    try {
      const url = new URL(text);
      return (
        (url.protocol === 'ws:' || url.protocol === 'wss:') &&
        (url.protocol === 'wss:' || isPlaintextRelayHost(url.hostname)) &&
        url.hostname.length > 0 &&
        url.username === '' &&
        url.password === '' &&
        (url.port === '' || isRelayPort(url.port))
      );
    } catch {
      return false;
    }
  }
  const match = RELAY_ADDRESS.exec(text);
  if (!match) return false;
  return isRelayHost(match[1]) && isRelayPort(match[2]);
}

export function projectServiceSettings(raw: unknown): ServiceSettings {
  const value = (raw ?? {}) as Record<string, unknown>;
  const allowEnvironmentSelection = value.allowEnvironmentSelection === true;
  const relay = value.standaloneRelay;
  return {
    mode: value.mode === 'standalone' ? 'standalone' : 'cloud',
    cloudEnvironment:
      allowEnvironmentSelection &&
      CLOUD_ENVIRONMENTS.has(value.cloudEnvironment as CloudEnvironment)
        ? (value.cloudEnvironment as CloudEnvironment)
        : 'production',
    allowEnvironmentSelection,
    accountEmail: safeText(value.accountEmail, 254) || null,
    standaloneRelay:
      typeof relay === 'string' && isRelayAddress(relay) ? trimRustWhitespace(relay) : null,
    legacyStandaloneRelay: value.legacyStandaloneRelay === true,
    standalone: projectStandaloneServer(value.standalone),
    hostName: safeText(value.hostName, 255) || null,
    hostId: wireId(value.hostId, HOST_OR_DEVICE_ID_LIMIT),
    fingerprint: safeText(value.fingerprint, 128) || null,
    error: safeText(value.error, 200) || undefined
  };
}

function projectStandaloneServer(raw: unknown): StandaloneServerInfo | null {
  if (!raw || typeof raw !== 'object') return null;
  const value = raw as Record<string, unknown>;
  const accessOrigin = safeOrigin(value.accessOrigin);
  const hostId = wireId(value.hostId, HOST_OR_DEVICE_ID_LIMIT);
  if (!accessOrigin || !hostId) return null;
  return {
    accessOrigin,
    displayName: safeText(value.displayName, 120) || 'WhaleRein Hub',
    hostId,
    authorityId: wireId(value.authorityId),
    caConfigured: value.caConfigured === true
  };
}

export function projectEnrollUriInfo(raw: unknown): EnrollUriInfo {
  const value = (raw ?? {}) as Record<string, unknown>;
  const accessOrigin = safeOrigin(value.accessOrigin);
  const hasToken = value.hasToken === true;
  const isValid = value.isValid === true && hasToken && accessOrigin !== '';
  return {
    accessOrigin,
    hasToken,
    isInsecureHttp: accessOrigin
      ? accessOrigin.startsWith('http://')
      : value.isInsecureHttp === true,
    isValid
  };
}

function projectEnrollStep(raw: unknown): EnrollStep | null {
  if (!raw || typeof raw !== 'object') return null;
  const value = raw as Record<string, unknown>;
  const id = value.id as EnrollStepId;
  const status = value.status as EnrollStepStatus;
  if (!ENROLL_STEP_IDS.has(id) || !ENROLL_STEP_STATUSES.has(status)) return null;
  const code =
    typeof value.code === 'string' && /^[a-z0-9_]{1,64}$/.test(value.code) ? value.code : null;
  return { id, status, code, message: safeStepMessage(value.message) };
}

export function projectEnrollResult(raw: unknown): EnrollResult {
  const value = (raw ?? {}) as Record<string, unknown>;
  const steps = projectList(value.steps, projectEnrollStep, 3);
  const server = value.server ? projectServiceSettings(value.server) : null;
  return {
    steps,
    // A partial success must never be presented as an enrolled Hub: only a
    // projected Standalone profile proves the configuration was persisted.
    server: server && server.mode === 'standalone' && server.standalone ? server : null
  };
}

export function projectSignInView(raw: unknown): SignInView {
  const value = (raw ?? {}) as Record<string, unknown>;
  return {
    state: SIGN_IN_STATES.has(value.state as SignInView['state'])
      ? (value.state as SignInView['state'])
      : 'idle',
    url: safeHttpUrl(value.url) || null,
    error: safeText(value.error, 200) || null
  };
}

function projectRecentError(raw: unknown): RecentError | null {
  if (!raw || typeof raw !== 'object') return null;
  const value = raw as Record<string, unknown>;
  const code = safeText(pick(value, 'code'), 64);
  const traceId = safeText(pick(value, 'trace_id', 'traceId'), 64);
  if (!code && !traceId) return null;
  return {
    code: code || 'unknown',
    layer: ERROR_LAYERS.has(pick(value, 'layer') as ErrorLayer)
      ? (pick(value, 'layer') as ErrorLayer)
      : 'other',
    traceId,
    message: safeText(pick(value, 'message'), 280),
    atUnixMs: timestamp(pick(value, 'at_unix_ms', 'atUnixMs')) ?? 0
  };
}

function projectList<T>(raw: unknown, project: (row: unknown) => T | null, limit: number): T[] {
  if (!Array.isArray(raw)) return [];
  return raw
    .map(project)
    .filter((item): item is T => item !== null)
    .slice(0, limit);
}

function projectBuild(raw: unknown): BuildInfo {
  const value = (raw ?? {}) as Record<string, unknown>;
  return {
    name: safeText(pick(value, 'name'), 60) || 'whalerein-hub',
    version: safeText(pick(value, 'version'), 40) || 'unknown',
    target: safeText(pick(value, 'target'), 60) || 'unknown',
    profile: safeText(pick(value, 'profile'), 20) || 'unknown',
    gitCommit: safeText(pick(value, 'git_commit', 'gitCommit'), 64) || null
  };
}

function projectCloud(raw: unknown): SnapshotCloud {
  const value = (raw ?? {}) as Record<string, unknown>;
  const state = pick(value, 'state');
  return {
    state: CLOUD_STATES.has(state as CloudState) ? (state as CloudState) : 'disabled',
    authority: safeText(pick(value, 'authority'), 120) || null,
    reconnects: count(pick(value, 'reconnects')),
    lastReadyUnixMs: timestamp(pick(value, 'last_ready_unix_ms', 'lastReadyUnixMs')),
    lastError: projectRecentError(pick(value, 'last_error', 'lastError'))
  };
}

function projectSnapshotSource(raw: unknown): SnapshotSource | null {
  if (!raw || typeof raw !== 'object') return null;
  const value = raw as Record<string, unknown>;
  const product = safeText(pick(value, 'product'), 40);
  const label = safeText(pick(value, 'name'), 80);
  if (!product && !label) return null;
  const state = pick(value, 'state');
  return {
    product: product || 'Agent',
    label: label || 'Unnamed agent',
    state: SOURCE_STATES.has(state as SnapshotSourceState)
      ? (state as SnapshotSourceState)
      : 'offline',
    channels: count(pick(value, 'channels')),
    watches: count(pick(value, 'watches')),
    lastAttachedUnixMs: timestamp(pick(value, 'last_attached_unix_ms', 'lastAttachedUnixMs')),
    lastError: projectRecentError(pick(value, 'last_error', 'lastError'))
  };
}

function projectChannel(raw: unknown): SnapshotChannel | null {
  if (!raw || typeof raw !== 'object') return null;
  const value = raw as Record<string, unknown>;
  const id = safeText(pick(value, 'id'), 64);
  if (!id) return null;
  const state = pick(value, 'state');
  return {
    id,
    source: safeText(pick(value, 'source'), 40),
    state: CHANNEL_STATES.has(state as ChannelState) ? (state as ChannelState) : 'closed',
    watches: count(pick(value, 'watches')),
    openedUnixMs: timestamp(pick(value, 'opened_unix_ms', 'openedUnixMs')) ?? 0,
    lastActivityUnixMs: timestamp(pick(value, 'last_activity_unix_ms', 'lastActivityUnixMs'))
  };
}

function projectWatch(raw: unknown): SnapshotWatch | null {
  if (!raw || typeof raw !== 'object') return null;
  const value = raw as Record<string, unknown>;
  const id = safeText(pick(value, 'id'), 64);
  if (!id) return null;
  const state = pick(value, 'state');
  return {
    id,
    channel: safeText(pick(value, 'channel'), 64),
    source: safeText(pick(value, 'source'), 40),
    state: WATCH_STATES.has(state as WatchState) ? (state as WatchState) : 'closed',
    replacements: count(pick(value, 'replacements')),
    startedUnixMs: timestamp(pick(value, 'started_unix_ms', 'startedUnixMs')) ?? 0
  };
}

/** Project the canonical snapshot. Unknown or malformed values degrade safely. */
export function projectRuntimeSnapshot(raw: unknown): RuntimeSnapshot {
  const value = (raw ?? {}) as Record<string, unknown>;
  return {
    schemaVersion: count(pick(value, 'schema_version', 'schemaVersion')),
    generatedAtUnixMs: timestamp(pick(value, 'generated_at_unix_ms', 'generatedAtUnixMs')) ?? 0,
    startedAtUnixMs: timestamp(pick(value, 'started_at_unix_ms', 'startedAtUnixMs')) ?? 0,
    build: projectBuild(pick(value, 'build')),
    cloud: projectCloud(pick(value, 'cloud')),
    sources: projectList(pick(value, 'sources'), projectSnapshotSource, 100),
    channels: projectList(pick(value, 'channels'), projectChannel, 200),
    watches: projectList(pick(value, 'watches'), projectWatch, 200),
    recentErrors: projectList(pick(value, 'recent_errors', 'recentErrors'), projectRecentError, 20)
  };
}

/**
 * The diagnostics endpoint is intentionally displayable, so it bypasses the
 * secret redactor. Only a loopback host and port are accepted.
 */
export function projectDiagnosticsEndpoint(raw: unknown): DiagnosticsEndpoint {
  const value = (raw ?? {}) as Record<string, unknown>;
  const endpoint = typeof value.endpoint === 'string' ? value.endpoint.trim() : '';
  return { endpoint: loopbackEndpoint(endpoint) };
}

function loopbackEndpoint(value: string): string | null {
  const match = /^(?:\[([0-9a-f:]+)\]|([0-9.]+)):(\d{1,5})$/i.exec(value);
  if (!match) return null;
  const host = (match[1] ?? match[2] ?? '').toLowerCase();
  const port = Number(match[3]);
  if (!Number.isInteger(port) || port < 1 || port > 65535) return null;
  const loopback = host === '::1' || host === '127.0.0.1' || host.startsWith('127.');
  return loopback ? value : null;
}

/** Project the control rows used only for switch state and setup hints. */
function projectSourceControl(raw: unknown): SourceControl | null {
  if (!raw || typeof raw !== 'object') return null;
  const value = raw as Record<string, unknown>;
  const id = typeof value.id === 'string' ? value.id.trim() : '';
  if (!id || id.length > 256) return null;
  return {
    id,
    product: safeText(value.product, 40) || 'Agent',
    label: safeText(value.label, 80) || 'Unnamed agent',
    status: SOURCE_CONTROL_STATUSES.has(value.status as SourceControlStatus)
      ? (value.status as SourceControlStatus)
      : null,
    remoteEnabled: value.remoteEnabled === true,
    canToggle: value.canToggle === true,
    ...(value.readOnly === true ? { readOnly: true } : {}),
    detail: safeText(value.detail, 220) || null,
    agentId: wireId(value.agentId),
    profile: safeText(value.profile, 80) || null,
    clients: count(value.clients),
    conflict: value.conflict === true,
    appServer: projectDshAppServer(value.appServer)
  };
}

export function projectSourceControls(raw: unknown): SourceControl[] {
  if (!Array.isArray(raw)) return [];
  return raw.map(projectSourceControl).filter((source): source is SourceControl => source !== null);
}

export function projectPairingInfo(raw: unknown): PairingInfo {
  const value = (raw ?? {}) as Record<string, unknown>;
  const expires = Number(value.expiresAtUnixMs);
  return {
    // Core accepts pairing URIs up to 8192 bytes and Access percent-encodes the
    // Host id, so a valid invitation can legitimately exceed 512 characters.
    // Pass it through unchanged; a local cap corrupts the QR and copyable link.
    invitation: typeof value.invitation === 'string' ? value.invitation.replace(/\s+/g, '') : '',
    fingerprint: safeText(value.fingerprint, 64),
    expiresAtUnixMs: Number.isFinite(expires) && expires > 0 ? Math.trunc(expires) : null
  };
}

export function projectPairingStatus(raw: unknown): PairingStatus {
  const value = (raw ?? {}) as Record<string, unknown>;
  return {
    state: PAIRING_STATES.has(value.state as PairingState)
      ? (value.state as PairingState)
      : 'error',
    detail: safeText(value.detail, 200) || null
  };
}

/**
 * Project one opaque wire identifier according to the shared identifier
 * contract: printable ASCII graphics except `|` (the canonical-text/AAD
 * separator), with Host and Device ids up to 200 bytes and other opaque ids up
 * to 128. IDs are displayed as plain text (never HTML) and stay copyable, so
 * they are not passed through the message redactor.
 */
function wireId(value: unknown, limit = KEY_ID_LIMIT): string | null {
  if (typeof value !== 'string' || value.length === 0 || value.length > limit) return null;
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index);
    if (code < 0x21 || code > 0x7e || code === 0x7c) return null;
  }
  return value;
}

function rows<T>(value: unknown, project: (row: Record<string, unknown>) => T | null): T[] {
  if (!Array.isArray(value)) return [];
  return value.flatMap((row) => {
    const projected = row && typeof row === 'object' ? project(row) : null;
    return projected === null ? [] : [projected];
  });
}

export function projectOwnerSnapshot(raw: unknown): OwnerSnapshot {
  const value = (raw ?? {}) as Record<string, unknown>;
  return {
    clients: rows(value.clients, (row) => {
      const deviceId = wireId(row.device_id, HOST_OR_DEVICE_ID_LIMIT);
      if (!deviceId) return null;
      return {
        deviceId,
        displayName: safeText(row.display_name) || 'Unnamed device',
        platform: safeText(row.platform, 40) || 'Unknown platform',
        connectedAt: timestamp(row.connected_at),
        lastActivity: timestamp(row.last_activity),
        agents: rows(row.agents, (agent) => {
          const agentId = wireId(agent.agent_id);
          return agentId ? { agentId, name: safeText(agent.name) || 'Unnamed Agent' } : null;
        }),
        sessions: count(row.sessions),
        watches: count(row.watches)
      };
    }),
    pairedDevices: rows(value.paired_devices, (row) => {
      const deviceId = wireId(row.device_id, HOST_OR_DEVICE_ID_LIMIT);
      if (!deviceId) return null;
      return {
        deviceId,
        displayName: safeText(row.display_name) || 'Unnamed device',
        platform: safeText(row.platform, 40) || 'Unknown platform',
        revoked: row.revoked === true,
        lastActivity: timestamp(row.last_activity),
        connected: row.connected === true
      };
    }),
    pairingRequests: rows(value.pairing_requests, (row) => {
      const claimId = wireId(row.claim_id);
      const deviceId = wireId(row.device_id, HOST_OR_DEVICE_ID_LIMIT);
      if (!claimId || !deviceId) return null;
      const keyFingerprint =
        typeof row.key_fingerprint === 'string' &&
        /^[A-Fa-f0-9: -]{8,100}$/.test(row.key_fingerprint)
          ? row.key_fingerprint
          : '';
      if (!keyFingerprint) return null;
      return {
        claimId,
        deviceId,
        displayName: safeText(row.display_name) || 'Unnamed device',
        platform: safeText(row.platform, 40) || 'Unknown platform',
        keyFingerprint,
        expiresAt: timestamp(row.expires_at)
      };
    })
  };
}

export function projectIncarnation(raw: unknown): AgentIncarnation | null {
  const value = (raw ?? {}) as Record<string, unknown>;
  const currentInstanceId = wireId(value.current_instance_id);
  if (!currentInstanceId) return null;
  return {
    currentInstanceId,
    endpoint: safeText(value.endpoint, 80),
    startedAtUnixMs: timestamp(value.started_at_unix_ms)
  };
}

const APP_SERVER_STATES = new Set<AppServerState>([
  'missing',
  'update',
  'restart',
  'unhealthy',
  'conflict',
  'ready'
]);

function projectDshAppServer(raw: unknown): DshAppServerHealth | null {
  if (!raw || typeof raw !== 'object') return null;
  const value = raw as Record<string, unknown>;
  if (!APP_SERVER_STATES.has(value.state as AppServerState)) return null;
  return {
    state: value.state as AppServerState,
    bundledVersion: safeText(value.bundledVersion, 40),
    installedVersion: safeText(value.installedVersion, 40) || null,
    runningVersion: safeText(value.runningVersion, 40) || null,
    detail: safeText(value.detail, 180) || null,
    repairable: value.repairable === true
  };
}

export function projectCodexConnection(raw: unknown): CodexConnection {
  const value = (raw ?? {}) as Record<string, unknown>;
  if (value.state === 'connected' && Array.isArray(value.sources)) {
    return { state: 'connected', sources: projectSourceControls(value.sources) };
  }
  const command = (input: unknown) =>
    typeof input === 'string' && input.length <= 10000 && !/[\r\n]/.test(input) ? input : null;
  const cliCommand = command(value.cliCommand);
  if (value.state !== 'setup' || !cliCommand) {
    throw new HubBridgeError('Codex setup could not be prepared.');
  }
  return {
    state: 'setup',
    running: value.running === true,
    automatic: value.automatic === true,
    cliCommand,
    desktopCommand: command(value.desktopCommand),
    serverCommand: command(value.serverCommand)
  };
}
