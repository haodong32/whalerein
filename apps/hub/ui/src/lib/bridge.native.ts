import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

/**
 * The only window-facing service contract. No credentials, paths or endpoints
 * cross it, except the loopback diagnostics address that Advanced reveals.
 */
export type ServiceMode = 'standalone' | 'cloud';
export type CloudEnvironment = 'local' | 'staging' | 'production';
export type PairingState = 'idle' | 'waiting' | 'paired' | 'expired' | 'error';

/** Lifecycle of the Cloud relay connection, as reported by the runtime. */
export type CloudState = 'disabled' | 'connecting' | 'ready' | 'degraded' | 'stopped';
/** Runtime state of one registered agent. */
export type SnapshotSourceState = 'attached' | 'connecting' | 'offline' | 'failed' | 'stale';
/**
 * Control-side lifecycle reported by `list_sources`. It is the only status a
 * discovered but unregistered agent has, and it can disagree with a stale
 * snapshot, so the merge keeps it instead of guessing from `canToggle`.
 */
export type SourceControlStatus =
  | 'ready'
  | 'off'
  | 'notRunning'
  | 'needsSetup'
  | 'needsRestart'
  | 'unsupported'
  | 'identityUnstable'
  | 'error';
export type ChannelState = 'open' | 'closing' | 'closed' | 'failed';
export type WatchState = 'active' | 'replaced' | 'closed' | 'failed';
export type ErrorLayer =
  | 'runtime'
  | 'store'
  | 'cloud'
  | 'adapter'
  | 'router'
  | 'transport'
  | 'health'
  | 'observe'
  | 'other';

/** One redacted diagnostic record from the runtime ring buffer. */
export interface RecentError {
  code: string;
  layer: ErrorLayer;
  traceId: string;
  message: string;
  atUnixMs: number;
}

export interface SnapshotCloud {
  state: CloudState;
  authority: string | null;
  reconnects: number;
  lastReadyUnixMs: number | null;
  lastError: RecentError | null;
}

export interface SnapshotSource {
  product: string;
  label: string;
  state: SnapshotSourceState;
  channels: number;
  watches: number;
  lastAttachedUnixMs: number | null;
  lastError: RecentError | null;
}

export interface SnapshotChannel {
  id: string;
  source: string;
  state: ChannelState;
  watches: number;
  openedUnixMs: number;
  lastActivityUnixMs: number | null;
}

export interface SnapshotWatch {
  id: string;
  channel: string;
  source: string;
  state: WatchState;
  replacements: number;
  startedUnixMs: number;
}

export interface BuildInfo {
  name: string;
  version: string;
  target: string;
  profile: string;
  gitCommit: string | null;
}

/**
 * Canonical runtime status. Every cloud, agent, channel, watch, build, uptime
 * and recent-error value shown by this window comes from here.
 */
export interface RuntimeSnapshot {
  schemaVersion: number;
  generatedAtUnixMs: number;
  startedAtUnixMs: number;
  build: BuildInfo;
  cloud: SnapshotCloud;
  sources: SnapshotSource[];
  channels: SnapshotChannel[];
  watches: SnapshotWatch[];
  recentErrors: RecentError[];
}

export interface DiagnosticsEndpoint {
  endpoint: string | null;
}

export interface ServiceSettings {
  mode: ServiceMode;
  cloudEnvironment: CloudEnvironment;
  allowEnvironmentSelection: boolean;
  accountEmail: string | null;
  standaloneRelay: string | null;
  hostName: string | null;
  hostId: string | null;
  fingerprint: string | null;
  error?: string;
}

export interface SignInView {
  state: 'idle' | 'waiting' | 'signedIn' | 'expired' | 'error';
  url: string | null;
  error: string | null;
}

export type AppServerState = 'missing' | 'update' | 'restart' | 'unhealthy' | 'conflict' | 'ready';

export interface DshAppServerHealth {
  state: AppServerState;
  bundledVersion: string;
  installedVersion: string | null;
  runningVersion: string | null;
  detail: string | null;
  repairable: boolean;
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

export interface DshAppServerSetup {
  sources: SourceControl[];
  restartRequired: boolean;
}

export interface SourceControl {
  id: string;
  product: string;
  label: string;
  status: SourceControlStatus | null;
  remoteEnabled: boolean;
  canToggle: boolean;
  readOnly?: boolean;
  detail: string | null;
  agentId: string | null;
  profile: string | null;
  clients: number;
  conflict: boolean;
  appServer: DshAppServerHealth | null;
}

export interface OwnerClient {
  deviceId: string;
  displayName: string;
  platform: string;
  connectedAt: number | null;
  lastActivity: number | null;
  agents: { agentId: string; name: string }[];
  sessions: number;
  watches: number;
}

export interface OwnerPairedDevice {
  deviceId: string;
  displayName: string;
  platform: string;
  revoked: boolean;
  lastActivity: number | null;
  connected: boolean;
}

export interface OwnerPairingRequest {
  claimId: string;
  deviceId: string;
  displayName: string;
  platform: string;
  keyFingerprint: string;
  expiresAt: number | null;
}

export interface OwnerSnapshot {
  clients: OwnerClient[];
  pairedDevices: OwnerPairedDevice[];
  pairingRequests: OwnerPairingRequest[];
}

export interface AgentIncarnation {
  currentInstanceId: string;
  endpoint: string;
  startedAtUnixMs: number | null;
}

export interface PairingInfo {
  invitation: string;
  fingerprint: string;
  expiresAtUnixMs: number | null;
}

export interface PairingStatus {
  state: PairingState;
  detail: string | null;
}

export type CodexClient = 'cli' | 'desktop';

export type CodexConnection =
  | { state: 'connected'; sources: SourceControl[] }
  | {
      state: 'setup';
      running: boolean;
      automatic: boolean;
      cliCommand: string;
      desktopCommand: string | null;
      serverCommand: string | null;
    };

function projectCodexConnection(raw: unknown): CodexConnection {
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

export interface HubBridge {
  runtimeSnapshot(): Promise<RuntimeSnapshot>;
  ownerSnapshot(): Promise<OwnerSnapshot>;
  ownerAgentIncarnation(agentId: string): Promise<AgentIncarnation | null>;
  disconnectDevice(deviceId: string): Promise<void>;
  revokeDevice(deviceId: string): Promise<void>;
  decidePairing(claimId: string, approve: boolean): Promise<void>;
  diagnosticsEndpoint(): Promise<DiagnosticsEndpoint>;
  serviceSettings(): Promise<ServiceSettings>;
  switchServiceMode(mode: ServiceMode, cloudEnvironment: CloudEnvironment): Promise<void>;
  setStandaloneRelay(address: string): Promise<void>;
  beginCloudSignIn(): Promise<void>;
  cancelCloudSignIn(): Promise<void>;
  signInStatus(): Promise<SignInView>;
  signOutCloud(): Promise<void>;
  confirmNative(title: string, message: string): Promise<boolean>;
  onConnectCodex(connect: (id: string) => void): Promise<() => void>;
  onStateChanged(refresh: () => void): Promise<() => void>;
  openAdvancedWindow(): Promise<void>;
  exportDiagnostics(): Promise<boolean>;
  openLogsFolder(): Promise<void>;
  openExternalUrl(url: string): Promise<void>;
  listSources(): Promise<SourceControl[]>;
  applyDshAppServer(id: string): Promise<DshAppServerSetup>;
  connectCodex(id: string): Promise<CodexConnection>;
  restartCodexClient(id: string, client: CodexClient): Promise<void>;
  setSourceRemoteEnabled(id: string, enabled: boolean): Promise<SourceControl[]>;
  beginStandalonePairing(): Promise<PairingInfo>;
  cancelStandalonePairing(): Promise<void>;
  pairingStatus(): Promise<PairingStatus>;
  openPairingWindow(): Promise<void>;
  closeWindow(label?: 'settings' | 'pairing' | 'advanced'): Promise<void>;
}

export const HUB_WINDOW_CLOSED_EVENT = 'whalerein:hub-window-closed';

export class HubBridgeError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'HubBridgeError';
  }
}

const SECRET_PATTERNS: Array<[RegExp, string]> = [
  [/-----BEGIN [^-]{1,80}-----[\s\S]*?-----END [^-]{1,80}-----/g, '[redacted secret]'],
  [/\b(?:https?|wss?|mqtts?):\/\/[^\s"'<>]+/gi, '[redacted endpoint]'],
  [/\bBearer\s+[A-Za-z0-9._~+/=-]+/gi, '[redacted credential]'],
  [
    /\b(?:token|secret|password|authorization|credential)\s*[=:]\s*[^\s,;)]+/gi,
    '[redacted credential]'
  ],
  [/\b(?:sk|pk|rk|tok|pat)[-_][A-Za-z0-9_-]{6,}\b/gi, '[redacted credential]'],
  [/\b[A-Za-z]:\\[^\s"'<>]+/g, '[redacted path]'],
  [/(^|[\s("'=])\/(?:[^\s"'<>]+)/g, '$1[redacted path]'],
  [/\b[^\s"'<>]*\.(?:sock|socket|pem|key)\b/gi, '[redacted path]'],
  [/\b(?:localhost|(?:\d{1,3}\.){3}\d{1,3})(?::\d+)?\b/gi, '[redacted endpoint]']
];

/**
 * Removes transport details that must never reach a WebView. Display-safe projections
 * are still passed through this boundary so a buggy source cannot leak a path or secret.
 */
export function redact(value: string): string {
  let result = value;
  for (const [pattern, replacement] of SECRET_PATTERNS)
    result = result.replace(pattern, replacement);
  return result;
}

export function safeText(value: unknown, limit = 120): string {
  if (typeof value !== 'string') return '';
  return redact(value).replace(/\s+/g, ' ').trim().slice(0, limit);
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
export const HUB_STATE_CHANGED = 'hub-state-changed';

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

function safeHttpUrl(raw: unknown): string {
  if (typeof raw !== 'string') return '';
  const value = raw.trim();
  if (!value) return '';
  try {
    const url = new URL(value);
    if (
      (url.protocol === 'https:' || (url.protocol === 'http:' && url.hostname === '127.0.0.1')) &&
      !url.username &&
      !url.password
    )
      return url.toString();
  } catch {
    // An unusable sign-in URL is dropped instead of rendered.
  }
  return '';
}

export const RELAY_ADDRESS = /^[a-z0-9.:[\]_-]+:\d{1,5}$/i;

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
    standaloneRelay: typeof relay === 'string' && RELAY_ADDRESS.test(relay) ? relay : null,
    hostName: safeText(value.hostName, 255) || null,
    hostId: ownerId(value.hostId),
    fingerprint: safeText(value.fingerprint, 128) || null,
    error: safeText(value.error, 200) || undefined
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

function projectRecentErrors(raw: unknown): RecentError[] {
  if (!Array.isArray(raw)) return [];
  return raw
    .map(projectRecentError)
    .filter((entry): entry is RecentError => entry !== null)
    .slice(0, 20);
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

function projectSnapshotSources(raw: unknown): SnapshotSource[] {
  if (!Array.isArray(raw)) return [];
  return raw
    .map(projectSnapshotSource)
    .filter((source): source is SnapshotSource => source !== null)
    .slice(0, 100);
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

function projectChannels(raw: unknown): SnapshotChannel[] {
  if (!Array.isArray(raw)) return [];
  return raw
    .map(projectChannel)
    .filter((channel): channel is SnapshotChannel => channel !== null)
    .slice(0, 200);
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

function projectWatches(raw: unknown): SnapshotWatch[] {
  if (!Array.isArray(raw)) return [];
  return raw
    .map(projectWatch)
    .filter((watch): watch is SnapshotWatch => watch !== null)
    .slice(0, 200);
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
    sources: projectSnapshotSources(pick(value, 'sources')),
    channels: projectChannels(pick(value, 'channels')),
    watches: projectWatches(pick(value, 'watches')),
    recentErrors: projectRecentErrors(pick(value, 'recent_errors', 'recentErrors'))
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
    agentId: ownerId(value.agentId),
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

function projectPairingInfo(raw: unknown): PairingInfo {
  const value = (raw ?? {}) as Record<string, unknown>;
  const expires = Number(value.expiresAtUnixMs);
  return {
    invitation:
      typeof value.invitation === 'string'
        ? value.invitation.replace(/\s+/g, '').slice(0, 512)
        : '',
    fingerprint: safeText(value.fingerprint, 64),
    expiresAtUnixMs: Number.isFinite(expires) && expires > 0 ? Math.trunc(expires) : null
  };
}

function projectPairingStatus(raw: unknown): PairingStatus {
  const value = (raw ?? {}) as Record<string, unknown>;
  return {
    state: PAIRING_STATES.has(value.state as PairingState)
      ? (value.state as PairingState)
      : 'error',
    detail: safeText(value.detail, 200) || null
  };
}

function ownerId(value: unknown): string | null {
  return typeof value === 'string' && /^[A-Za-z0-9_-]{1,128}$/.test(value) ? value : null;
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
      const deviceId = ownerId(row.device_id);
      if (!deviceId) return null;
      return {
        deviceId,
        displayName: safeText(row.display_name) || 'Unnamed device',
        platform: safeText(row.platform, 40) || 'Unknown platform',
        connectedAt: timestamp(row.connected_at),
        lastActivity: timestamp(row.last_activity),
        agents: rows(row.agents, (agent) => {
          const agentId = ownerId(agent.agent_id);
          return agentId ? { agentId, name: safeText(agent.name) || 'Unnamed Agent' } : null;
        }),
        sessions: count(row.sessions),
        watches: count(row.watches)
      };
    }),
    pairedDevices: rows(value.paired_devices, (row) => {
      const deviceId = ownerId(row.device_id);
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
      const claimId = ownerId(row.claim_id);
      const deviceId = ownerId(row.device_id);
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
  const currentInstanceId = ownerId(value.current_instance_id);
  if (!currentInstanceId) return null;
  return {
    currentInstanceId,
    endpoint: safeText(value.endpoint, 80),
    startedAtUnixMs: timestamp(value.started_at_unix_ms)
  };
}

export function createTauriBridge(): HubBridge {
  return {
    async runtimeSnapshot() {
      return projectRuntimeSnapshot(await invoke<unknown>('runtime_snapshot'));
    },
    async ownerSnapshot() {
      return projectOwnerSnapshot(await invoke<unknown>('owner_snapshot'));
    },
    async ownerAgentIncarnation(agentId) {
      return projectIncarnation(await invoke<unknown>('owner_agent_incarnation', { agentId }));
    },
    async disconnectDevice(deviceId) {
      await invoke('disconnect_device', { deviceId });
    },
    async revokeDevice(deviceId) {
      await invoke('revoke_device', { deviceId });
    },
    async decidePairing(claimId, approve) {
      await invoke('decide_pairing', { claimId, approve });
    },
    async diagnosticsEndpoint() {
      return projectDiagnosticsEndpoint(await invoke<unknown>('diagnostics_endpoint'));
    },
    async serviceSettings() {
      return projectServiceSettings(await invoke<unknown>('service_settings'));
    },
    async switchServiceMode(mode, cloudEnvironment) {
      await invoke('switch_service_mode', { mode, cloudEnvironment });
    },
    async setStandaloneRelay(address) {
      await invoke('set_standalone_relay', { address });
    },
    async beginCloudSignIn() {
      await invoke('begin_cloud_sign_in');
    },
    async cancelCloudSignIn() {
      await invoke('cancel_cloud_sign_in');
    },
    async signInStatus() {
      return projectSignInView(await invoke('sign_in_status'));
    },
    async signOutCloud() {
      await invoke('sign_out_cloud');
    },
    async confirmNative(title, message) {
      return invoke<boolean>('confirm_native', { title, message });
    },
    async onConnectCodex(connect) {
      return listen<string>('hub-connect-codex', ({ payload }) => {
        if (typeof payload === 'string' && payload.length > 0 && payload.length <= 256)
          connect(payload);
      });
    },
    async onStateChanged(refresh) {
      return listen(HUB_STATE_CHANGED, refresh);
    },
    async openAdvancedWindow() {
      await invoke('open_advanced_window');
    },
    async exportDiagnostics() {
      return invoke<boolean>('export_diagnostics');
    },
    async openLogsFolder() {
      await invoke('open_logs_folder');
    },
    async openExternalUrl(url) {
      await invoke('open_external_url', { url });
    },
    async listSources() {
      return projectSourceControls(await invoke<unknown>('list_sources'));
    },
    async applyDshAppServer(id) {
      const result = await invoke<Record<string, unknown>>('apply_dsh_app_server', { id });
      return {
        sources: projectSourceControls(result.sources),
        restartRequired: result.restartRequired === true
      };
    },
    async connectCodex(id) {
      return projectCodexConnection(await invoke<unknown>('connect_codex', { id }));
    },
    async restartCodexClient(id, client) {
      await invoke('restart_codex_client', { id, client });
    },
    async setSourceRemoteEnabled(id, enabled) {
      return projectSourceControls(
        await invoke<unknown>('set_source_remote_enabled', { id, enabled })
      );
    },
    async beginStandalonePairing() {
      return projectPairingInfo(await invoke<unknown>('begin_standalone_pairing'));
    },
    async cancelStandalonePairing() {
      await invoke('cancel_standalone_pairing');
    },
    async pairingStatus() {
      return projectPairingStatus(await invoke<unknown>('pairing_status'));
    },
    async openPairingWindow() {
      await invoke('open_pairing_window');
    },
    async closeWindow(label) {
      const target = label ?? 'settings';
      await invoke('close_window', { label: target });
    }
  };
}
