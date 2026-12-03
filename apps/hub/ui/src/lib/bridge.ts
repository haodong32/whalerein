import { invoke } from '@tauri-apps/api/core';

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
  configuredMode: string;
  enrolled: boolean;
  restartRequired: boolean;
  error?: string;
}

export interface CloudEnrollmentStart {
  approvalUrl: string;
  state: string;
  error?: string;
}

export interface CloudEnrollmentStatus {
  state: string;
  approvalUrl?: string;
  error?: string;
}

/**
 * Control projection for one agent. `list_sources` carries the switch state and
 * the control-side lifecycle; the runtime snapshot carries live status when the
 * agent is part of the runtime.
 */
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
  capabilities: string[];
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

export interface CloudRecovery {
  approvalUrl: string;
  status: 'idle' | 'waiting' | 'recovered' | 'failed';
  error: string | null;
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
  setServiceMode(mode: ServiceMode, cloudEnvironment: CloudEnvironment): Promise<ServiceSettings>;
  beginCloudEnrollment(cloudEnvironment: CloudEnvironment): Promise<CloudEnrollmentStart>;
  cloudEnrollmentStatus(): Promise<CloudEnrollmentStatus>;
  restartHub(): Promise<void>;
  openExternalUrl(url: string): Promise<void>;
  listSources(): Promise<SourceControl[]>;
  applyDshAppServer(id: string): Promise<DshAppServerSetup>;
  connectCodex(id: string): Promise<CodexConnection>;
  restartCodexClient(id: string, client: CodexClient): Promise<void>;
  setSourceRemoteEnabled(id: string, enabled: boolean): Promise<SourceControl[]>;
  beginStandalonePairing(): Promise<PairingInfo>;
  cancelStandalonePairing(): Promise<void>;
  pairingStatus(): Promise<PairingStatus>;
  beginCloudRecovery(): Promise<CloudRecovery>;
  cloudRecoveryStatus(): Promise<CloudRecovery>;
  openPairingWindow(): Promise<void>;
  closeWindow(label?: 'settings' | 'pairing'): Promise<void>;
  quitHub(): Promise<void>;
  /**
   * Optional UI extension: the reviewed command list has no command for a manually
   * entered device invitation. The Rust side may implement this name; when it does
   * not, the form reports a safe remediation instead of breaking the window.
   */
  submitDeviceInvitation(invitation: string): Promise<void>;
}

export const HUB_WINDOW_CLOSED_EVENT = 'whalerein:hub-window-closed';

export interface BridgeCall {
  command: string;
  args?: Record<string, unknown>;
  at: number;
}

/** Browser-only controls used by the Playwright acceptance suite. */
export interface HubMockControl {
  readonly calls: BridgeCall[];
  setPairingState(state: PairingState, detail?: string | null): void;
  finishPairingClaim(): void;
  setEnrollmentState(state: string, error?: string | null): void;
  setCloudState(state: CloudState, message?: string | null): void;
  setNetwork(state: 'ok' | 'error'): void;
  setCodexSocketReady(): void;
  setDshControlOffline(): void;
  setDiscoveryFailure(enabled: boolean): void;
  setExternalPresence(agent: boolean, device: boolean): void;
  /**
   * Hold the next source reads open while capturing their response at request
   * time, so a test can prove a stale response never overwrites newer data.
   */
  holdNextSourceResponses(count: number, delayMs?: number): void;
  resetCalls(): void;
}

declare global {
  interface Window {
    __TAURI_INTERNALS__?: unknown;
    __whaleReinHubMock?: HubMockControl;
  }
}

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

const SERVICE_MODES = new Set<ServiceMode>(['cloud', 'standalone']);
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
const PAIRING_STATES = new Set<PairingState>(['idle', 'waiting', 'paired', 'expired', 'error']);
const RECOVERY_STATES = new Set<CloudRecovery['status']>([
  'idle',
  'waiting',
  'recovered',
  'failed'
]);

function pick(value: Record<string, unknown>, ...names: string[]): unknown {
  for (const name of names) if (name in value) return value[name];
  return undefined;
}

function count(value: unknown, limit = 1_000_000): number {
  const number = Number(value);
  if (!Number.isFinite(number) || number < 0) return 0;
  return Math.min(limit, Math.trunc(number));
}

/** Largest timestamp a JavaScript Date can represent without becoming invalid. */
const MAX_TIMESTAMP_MS = 8_640_000_000_000_000;

function timestamp(value: unknown): number | null {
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
    if ((url.protocol === 'https:' || url.protocol === 'http:') && !url.username && !url.password)
      return url.toString();
  } catch {
    // An unusable approval URL is dropped instead of rendered.
  }
  return '';
}

function projectServiceSettings(raw: unknown): ServiceSettings {
  const value = (raw ?? {}) as Record<string, unknown>;
  const mode = SERVICE_MODES.has(value.mode as ServiceMode)
    ? (value.mode as ServiceMode)
    : 'standalone';
  return {
    mode,
    cloudEnvironment: CLOUD_ENVIRONMENTS.has(value.cloudEnvironment as CloudEnvironment)
      ? (value.cloudEnvironment as CloudEnvironment)
      : 'local',
    configuredMode: safeText(value.configuredMode, 48) || mode,
    enrolled: value.enrolled === true,
    restartRequired: value.restartRequired === true,
    error: safeText(value.error, 200) || undefined
  };
}

function projectEnrollmentStart(raw: unknown): CloudEnrollmentStart {
  const value = (raw ?? {}) as Record<string, unknown>;
  return {
    approvalUrl: safeHttpUrl(value.approvalUrl),
    state: safeText(value.state, 32).toLowerCase() || 'waiting',
    error: safeText(value.error, 200) || undefined
  };
}

function projectEnrollmentStatus(raw: unknown): CloudEnrollmentStatus {
  const value = (raw ?? {}) as Record<string, unknown>;
  return {
    state: safeText(value.state, 32).toLowerCase() || 'waiting',
    approvalUrl: safeHttpUrl(value.approvalUrl) || undefined,
    error: safeText(value.error, 200) || undefined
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
  const capabilities = Array.isArray(value.capabilities)
    ? [
        ...new Set(
          value.capabilities
            .filter((item): item is string => typeof item === 'string')
            .map((item) => item.trim())
            .filter((item) => /^[a-z][a-z0-9-]{0,23}$/i.test(item))
        )
      ].slice(0, 8)
    : [];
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
    appServer: projectDshAppServer(value.appServer),
    capabilities
  };
}

function projectSourceControls(raw: unknown): SourceControl[] {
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

function projectRecovery(raw: unknown): CloudRecovery {
  const value = (raw ?? {}) as Record<string, unknown>;
  return {
    approvalUrl: safeHttpUrl(value.approvalUrl),
    status: RECOVERY_STATES.has(value.status as CloudRecovery['status'])
      ? (value.status as CloudRecovery['status'])
      : 'idle',
    error: safeText(value.error, 200) || null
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

function projectOwnerSnapshot(raw: unknown): OwnerSnapshot {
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

function projectIncarnation(raw: unknown): AgentIncarnation | null {
  const value = (raw ?? {}) as Record<string, unknown>;
  const currentInstanceId = ownerId(value.current_instance_id);
  if (!currentInstanceId) return null;
  return {
    currentInstanceId,
    endpoint: safeText(value.endpoint, 80),
    startedAtUnixMs: timestamp(value.started_at_unix_ms)
  };
}

function createTauriBridge(): HubBridge {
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
    async setServiceMode(mode, cloudEnvironment) {
      return projectServiceSettings(
        await invoke<unknown>('set_service_mode', { mode, cloudEnvironment })
      );
    },
    async beginCloudEnrollment(cloudEnvironment) {
      return projectEnrollmentStart(
        await invoke<unknown>('begin_cloud_enrollment', { cloudEnvironment })
      );
    },
    async cloudEnrollmentStatus() {
      return projectEnrollmentStatus(await invoke<unknown>('cloud_enrollment_status'));
    },
    async restartHub() {
      await invoke('restart_hub_app');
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
    async beginCloudRecovery() {
      return projectRecovery(await invoke<unknown>('begin_cloud_recovery'));
    },
    async cloudRecoveryStatus() {
      return projectRecovery(await invoke<unknown>('cloud_recovery_status'));
    },
    async openPairingWindow() {
      await invoke('open_pairing_window');
    },
    async closeWindow(label) {
      const target = label ?? (window.location.hash.includes('pairing') ? 'pairing' : 'settings');
      await invoke('close_window', { label: target });
    },
    async quitHub() {
      await invoke('quit_hub');
    },
    async submitDeviceInvitation(invitation) {
      try {
        await invoke('submit_device_invitation', { invitation });
      } catch (error) {
        const message = String((error as { message?: unknown } | null)?.message ?? error ?? '');
        if (/not found|unknown command|not allowed/i.test(message)) {
          throw new HubBridgeError(
            'This Hub build does not accept a typed device invitation yet. Use the invitation shown above.'
          );
        }
        throw error;
      }
    }
  };
}

type Scenario =
  | 'default'
  | 'ready'
  | 'off'
  | 'notRunning'
  | 'needsSetup'
  | 'needsSetupRestart'
  | 'needsRestart'
  | 'unsupported'
  | 'error'
  | 'inactive'
  | 'unavailable'
  | 'degraded'
  | 'connecting'
  | 'offline'
  | 'merge'
  | 'errors'
  | 'no-diagnostics'
  | 'cloud'
  | 'cloud-disabled'
  | 'host-source'
  | 'cloud-unenrolled'
  | 'cloud-restart'
  | 'enrollment-error'
  | 'unconfigured'
  | 'empty'
  | 'loading'
  | 'network-error'
  | 'discovered'
  | 'identity-unstable'
  | 'codex-setup'
  | 'dsh-app-server-conflict';

const SCENARIOS = new Set<Scenario>([
  'default',
  'ready',
  'off',
  'notRunning',
  'needsSetup',
  'needsSetupRestart',
  'needsRestart',
  'unsupported',
  'error',
  'inactive',
  'unavailable',
  'degraded',
  'connecting',
  'offline',
  'merge',
  'errors',
  'no-diagnostics',
  'cloud',
  'cloud-disabled',
  'host-source',
  'cloud-unenrolled',
  'cloud-restart',
  'enrollment-error',
  'unconfigured',
  'empty',
  'loading',
  'network-error',
  'discovered',
  'identity-unstable',
  'codex-setup',
  'dsh-app-server-conflict'
]);

type MockAgentState =
  'ready' | 'off' | 'notRunning' | 'needsSetup' | 'needsRestart' | 'unsupported' | 'error';

const STATUS_SCENARIOS = new Set<Scenario>([
  'ready',
  'off',
  'notRunning',
  'needsSetup',
  'needsRestart',
  'unsupported',
  'error'
]);

interface MockAgent {
  id: string;
  product: string;
  label: string;
  status: SourceControlStatus;
  runtime: SnapshotSourceState | null;
  remoteEnabled: boolean;
  canToggle: boolean;
  detail: string | null;
  readOnly?: boolean;
  capabilities: string[];
  lastError?: RecentError | null;
  appServer?: DshAppServerHealth;
  /** Snapshot-only rows exercise the merge without a matching control. */
  snapshotOnly?: boolean;
  /**
   * Identity a discovered registration moves to after its first successful
   * enable, mirroring the Host replacing a registration key with the public id.
   */
  publicId?: string;
}

const RESTART_DETAIL =
  'Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough.';
const UNSUPPORTED_DETAIL = 'This agent type is not supported yet.';

function mockError(
  code: string,
  layer: ErrorLayer,
  message: string,
  atUnixMs = Date.now() - 45_000
): RecentError {
  return {
    code,
    layer,
    traceId: `trace-${code}`,
    message,
    atUnixMs
  };
}

function cloneAgent(agent: MockAgent): MockAgent {
  return { ...agent, capabilities: [...agent.capabilities] };
}

function stateToRuntime(state: MockAgentState, remoteEnabled: boolean): MockAgent {
  switch (state) {
    case 'ready':
      return {
        id: 'dsh_3080',
        product: 'DSH',
        label: 'DSH · web · :3080',
        status: 'ready',
        runtime: 'attached',
        remoteEnabled: true,
        canToggle: true,
        detail: null,
        capabilities: ['sessions', 'steer']
      };
    case 'off':
      return {
        id: 'dsh_3080',
        product: 'DSH',
        label: 'DSH · web · :3080',
        status: 'off',
        runtime: 'attached',
        remoteEnabled: false,
        canToggle: true,
        detail: null,
        capabilities: ['sessions', 'steer']
      };
    case 'notRunning':
      return {
        id: 'codex_office',
        product: 'Codex',
        label: 'Codex · Office CLI',
        status: 'notRunning',
        runtime: null,
        remoteEnabled: false,
        canToggle: false,
        detail: 'Start this agent first.',
        capabilities: []
      };
    case 'needsSetup':
      return {
        id: 'dsh_3080',
        product: 'DSH',
        label: 'DSH · web · :3080',
        status: 'needsSetup',
        runtime: null,
        remoteEnabled: false,
        canToggle: true,
        detail: 'Turn this on to install the WhaleRein plugin.',
        capabilities: []
      };
    case 'needsRestart':
      return {
        id: 'dsh_3080',
        product: 'DSH',
        label: 'DSH · web · :3080',
        status: 'needsRestart',
        runtime: null,
        remoteEnabled: false,
        canToggle: false,
        detail: RESTART_DETAIL,
        capabilities: []
      };
    case 'unsupported':
      return {
        id: 'preview_agent',
        product: 'Preview agent',
        label: 'Preview agent · unsupported build',
        status: 'unsupported',
        runtime: null,
        remoteEnabled: false,
        canToggle: false,
        detail: UNSUPPORTED_DETAIL,
        capabilities: []
      };
    case 'error':
      // The control projection says this registration is inconsistent while
      // the snapshot still reports the old successful attach. The control
      // error and its detail must win.
      return {
        id: 'dsh_3080',
        product: 'DSH',
        label: 'DSH · web · :3080',
        status: 'error',
        runtime: 'attached',
        remoteEnabled: false,
        canToggle: false,
        detail: 'This agent reported an inconsistent state. Restart it and retry.',
        capabilities: [],
        lastError: mockError(
          'adapter_attach_failed',
          'adapter',
          'The runtime snapshot still reports an old connection.'
        )
      };
  }
  return stateToRuntime(state === 'ready' ? 'ready' : 'off', remoteEnabled);
}

function demoStudio(): MockAgent {
  return {
    id: 'codex_studio',
    product: 'Codex',
    label: 'Codex · Studio Mac',
    status: 'ready',
    runtime: 'attached',
    remoteEnabled: true,
    canToggle: true,
    detail: null,
    capabilities: ['turns', 'approvals', 'sessions']
  };
}

function baseAgents(): MockAgent[] {
  return [
    demoStudio(),
    {
      id: 'dsh_default',
      product: 'DSH',
      label: 'DSH · Default profile',
      status: 'off',
      runtime: 'attached',
      remoteEnabled: false,
      canToggle: true,
      detail: null,
      capabilities: ['sessions', 'history']
    },
    {
      id: 'dsh_3080',
      product: 'DSH',
      label: 'DSH · web · :3080',
      status: 'off',
      runtime: null,
      remoteEnabled: false,
      canToggle: true,
      detail: null,
      capabilities: []
    },
    {
      id: 'codex_workshop',
      product: 'Codex',
      label: 'Codex · Workshop iMac',
      status: 'needsRestart',
      runtime: null,
      remoteEnabled: false,
      canToggle: false,
      detail: RESTART_DETAIL,
      capabilities: []
    },
    {
      id: 'codex_annex',
      product: 'Codex',
      label: 'Codex · Annex Mac',
      status: 'error',
      runtime: 'failed',
      remoteEnabled: false,
      canToggle: false,
      detail: null,
      capabilities: [],
      lastError: mockError(
        'adapter_attach_failed',
        'adapter',
        'This agent stopped responding. Check that it is running, then try again.'
      )
    },
    {
      id: 'codex_cli',
      product: 'Codex',
      label: 'Codex · Office CLI',
      status: 'notRunning',
      runtime: 'offline',
      remoteEnabled: false,
      canToggle: false,
      detail: null,
      capabilities: []
    },
    {
      id: 'dsh_legacy',
      product: 'DSH',
      label: 'DSH · Legacy profile',
      status: 'notRunning',
      runtime: 'offline',
      remoteEnabled: true,
      canToggle: true,
      detail: null,
      capabilities: []
    },
    {
      id: 'preview_agent',
      product: 'Preview agent',
      label: 'Preview agent · unsupported build',
      status: 'unsupported',
      runtime: null,
      remoteEnabled: false,
      canToggle: false,
      detail: UNSUPPORTED_DETAIL,
      capabilities: []
    }
  ];
}

function demoAgents(scenario: Scenario): MockAgent[] {
  if (scenario === 'dsh-app-server-conflict') {
    return [
      {
        ...stateToRuntime('needsSetup', false),
        id: 'dsh-plugin-conflict',
        label: 'DSH · Work',
        canToggle: false,
        appServer: {
          state: 'conflict',
          bundledVersion: '1.0.0',
          installedVersion: '1.0.0',
          runningVersion: null,
          detail: null,
          repairable: true
        }
      },
      {
        ...stateToRuntime('needsSetup', false),
        id: 'dsh-process-conflict',
        label: 'DSH · Studio',
        canToggle: false,
        appServer: {
          state: 'conflict',
          bundledVersion: '1.0.0',
          installedVersion: '1.0.0',
          runningVersion: '1.0.0',
          detail: null,
          repairable: false
        }
      },
      {
        ...stateToRuntime('needsSetup', false),
        id: 'dsh-plugin-missing',
        label: 'DSH · Archive',
        appServer: {
          state: 'missing',
          bundledVersion: '1.0.0',
          installedVersion: null,
          runningVersion: null,
          detail: null,
          repairable: true
        }
      }
    ];
  }
  if (scenario === 'codex-setup') {
    return [
      {
        id: 'codex-local',
        product: 'codex',
        label: 'Codex · Local',
        status: 'notRunning',
        runtime: null,
        remoteEnabled: false,
        canToggle: false,
        readOnly: true,
        detail: null,
        capabilities: []
      }
    ];
  }
  if (scenario === 'empty') return [];
  if (scenario === 'identity-unstable') {
    return [
      {
        id: 'unverified-codex-profile',
        product: 'Codex',
        label: 'Codex · Work',
        status: 'identityUnstable',
        runtime: null,
        remoteEnabled: false,
        canToggle: false,
        detail: 'Open the Agent with a durable profile before enabling remote control.',
        capabilities: []
      }
    ];
  }
  if (scenario === 'discovered') {
    const discovered: MockAgent = {
      id: 'registration_codex_restored',
      publicId: 'codex_restored',
      product: 'Codex',
      label: 'Codex · Restored Mac',
      status: 'needsSetup',
      runtime: null,
      remoteEnabled: false,
      canToggle: true,
      detail: null,
      capabilities: []
    };
    return [cloneAgent(discovered)];
  }
  if (scenario === 'needsSetupRestart') {
    return [demoStudio(), stateToRuntime('needsSetup', false)].map(cloneAgent);
  }
  if (scenario === 'merge') {
    // Two controls share a product/label, and two different snapshot rows share
    // another product/label with no control at all. Both pairs stay distinct.
    const rows: MockAgent[] = [
      {
        id: 'codex_shared_a',
        product: 'Codex',
        label: 'Codex · Shared workstation',
        status: 'off',
        runtime: 'attached',
        remoteEnabled: false,
        canToggle: true,
        detail: null,
        capabilities: ['turns']
      },
      {
        id: 'codex_shared_b',
        product: 'Codex',
        label: 'Codex · Shared workstation',
        status: 'notRunning',
        runtime: 'offline',
        remoteEnabled: false,
        canToggle: false,
        detail: null,
        capabilities: []
      },
      {
        id: 'snapshot_mirror_a',
        product: 'DSH',
        label: 'DSH · Mirror profile',
        status: 'ready',
        runtime: 'attached',
        remoteEnabled: false,
        canToggle: false,
        detail: null,
        capabilities: [],
        snapshotOnly: true
      },
      {
        id: 'snapshot_mirror_b',
        product: 'DSH',
        label: 'DSH · Mirror profile',
        status: 'notRunning',
        runtime: 'offline',
        remoteEnabled: false,
        canToggle: false,
        detail: null,
        capabilities: [],
        snapshotOnly: true
      }
    ];
    return rows.map(cloneAgent);
  }
  if (scenario === 'inactive') {
    return [
      stateToRuntime('notRunning', false),
      {
        ...stateToRuntime('notRunning', false),
        id: 'dsh_offline',
        product: 'DSH',
        label: 'DSH · Offline profile',
        remoteEnabled: true,
        canToggle: true
      }
    ].map(cloneAgent);
  }
  if (STATUS_SCENARIOS.has(scenario)) {
    const status = scenario as MockAgentState;
    return [demoStudio(), stateToRuntime(status, false)].map(cloneAgent);
  }
  const agents = baseAgents().map(cloneAgent);
  if (scenario === 'host-source') {
    // The Host-owned transport pseudo-source the runtime snapshot adds for
    // device channels and watches. It has no control row and must not become
    // an agent.
    agents.push({
      id: 'runtime:host:Host',
      product: 'host',
      label: 'Host',
      status: 'ready',
      runtime: 'attached',
      remoteEnabled: false,
      canToggle: false,
      detail: null,
      capabilities: [],
      snapshotOnly: true
    });
  }
  if (scenario === 'offline') {
    for (const agent of agents) {
      if (agent.id === 'codex_studio') {
        agent.runtime = 'offline';
        agent.remoteEnabled = true;
        agent.canToggle = true;
      }
    }
  }
  if (scenario === 'degraded' || scenario === 'connecting') {
    for (const agent of agents) {
      if (agent.id === 'codex_studio') agent.label = 'Codex · Design workstation';
      if (agent.id === 'codex_workshop') agent.label = 'Codex · Office iMac';
      if (agent.id === 'codex_cli') agent.label = 'Codex · Office CLI';
    }
  }
  if (
    scenario === 'cloud' ||
    scenario === 'cloud-unenrolled' ||
    scenario === 'cloud-restart' ||
    scenario === 'enrollment-error'
  ) {
    for (const agent of agents) {
      if (agent.id === 'codex_studio') agent.label = 'Codex · Design workstation';
      if (agent.id === 'codex_workshop') agent.label = 'Codex · Office iMac';
      if (agent.id === 'codex_cli') agent.label = 'Codex · Office CLI';
    }
  }
  return agents;
}

function initialServiceSettings(scenario: Scenario): ServiceSettings {
  if (scenario === 'cloud' || scenario === 'cloud-disabled') {
    return {
      mode: 'cloud',
      cloudEnvironment: 'production',
      configuredMode: 'cloud',
      enrolled: true,
      restartRequired: false
    };
  }
  if (scenario === 'degraded' || scenario === 'connecting') {
    return {
      mode: 'cloud',
      cloudEnvironment: 'production',
      configuredMode: 'cloud',
      enrolled: true,
      restartRequired: false
    };
  }
  if (scenario === 'cloud-unenrolled' || scenario === 'enrollment-error') {
    return {
      mode: 'standalone',
      cloudEnvironment: 'staging',
      configuredMode: 'cloud',
      enrolled: false,
      restartRequired: false
    };
  }
  if (scenario === 'cloud-restart') {
    return {
      mode: 'standalone',
      cloudEnvironment: 'staging',
      configuredMode: 'cloud',
      enrolled: true,
      restartRequired: true
    };
  }
  if (scenario === 'unconfigured') {
    return {
      mode: 'standalone',
      cloudEnvironment: 'local',
      configuredMode: 'unconfigured',
      enrolled: false,
      restartRequired: false
    };
  }
  return {
    mode: 'standalone',
    cloudEnvironment: 'local',
    configuredMode: 'standalone',
    enrolled: true,
    restartRequired: false
  };
}

interface MockCloud {
  state: CloudState;
  authority: string | null;
  lastError: RecentError | null;
  reconnects: number;
}

function initialCloud(scenario: Scenario): MockCloud {
  if (scenario === 'cloud' || scenario === 'cloud-restart') {
    return {
      state: 'ready',
      authority: 'cloud:northwind:design',
      lastError: null,
      reconnects: 3
    };
  }
  if (scenario === 'cloud-disabled') {
    return {
      state: 'disabled',
      authority: 'cloud:northwind:design',
      lastError: mockError(
        'transport_configuration_failed',
        'transport',
        'The relay transport could not start; check the broker settings and credentials.',
        Date.now() - 30_000
      ),
      reconnects: 0
    };
  }
  if (scenario === 'degraded') {
    return {
      state: 'degraded',
      authority: 'cloud:northwind:design',
      lastError: mockError(
        'cloud_link_degraded',
        'cloud',
        'The Cloud link is retrying; devices may be unable to connect.',
        Date.now() - 20_000
      ),
      reconnects: 5
    };
  }
  if (scenario === 'connecting') {
    return {
      state: 'connecting',
      authority: 'cloud:northwind:design',
      lastError: null,
      reconnects: 1
    };
  }
  if (scenario === 'unavailable') {
    return {
      state: 'stopped',
      authority: 'Studio Mac',
      lastError: mockError(
        'runtime_stopped',
        'runtime',
        'The local service stopped. Restart WhaleRein Hub from the footer, then try again.'
      ),
      reconnects: 0
    };
  }
  if (scenario === 'unconfigured') {
    return { state: 'disabled', authority: null, lastError: null, reconnects: 0 };
  }
  return {
    state: 'disabled',
    authority: 'Studio Mac',
    lastError: null,
    reconnects: 0
  };
}

function initialRecentErrors(scenario: Scenario): RecentError[] {
  if (scenario !== 'errors') return [];
  return [
    mockError(
      'store_write_failed',
      'store',
      'A local history write failed; try again.',
      Date.now() - 150_000
    ),
    mockError(
      'transport_stopped',
      'transport',
      'The relay transport stopped; check the broker settings and credentials.',
      Date.now() - 90_000
    ),
    mockError(
      'adapter_attach_failed',
      'adapter',
      'The agent could not be connected. Token=abc123 was removed.',
      Date.now() - 40_000
    ),
    // Beyond Date's representable range: the window must report an unusable
    // timestamp instead of crashing the recent-errors section.
    mockError(
      'clock_unrepresentable',
      'runtime',
      'The runtime reported an unusable error time.',
      Number.MAX_SAFE_INTEGER
    )
  ];
}

const MOCK_SERVICE_KEY = 'whalerein-hub.mock-service';
const MOCK_DIAGNOSTICS_ENDPOINT = '127.0.0.1:39471';

function readMockService(): { settings: ServiceSettings; configured: boolean } | null {
  try {
    const raw = window.sessionStorage.getItem(MOCK_SERVICE_KEY);
    if (!raw) return null;
    const value = JSON.parse(raw) as Record<string, unknown>;
    const stored = (value.settings ?? {}) as Record<string, unknown>;
    if (!SERVICE_MODES.has(stored.mode as ServiceMode)) return null;
    if (!CLOUD_ENVIRONMENTS.has(stored.cloudEnvironment as CloudEnvironment)) return null;
    return {
      settings: {
        mode: stored.mode as ServiceMode,
        cloudEnvironment: stored.cloudEnvironment as CloudEnvironment,
        configuredMode:
          typeof stored.configuredMode === 'string'
            ? stored.configuredMode
            : (stored.mode as string),
        enrolled: stored.enrolled === true,
        restartRequired: stored.restartRequired === true,
        error: typeof stored.error === 'string' ? stored.error : undefined
      },
      configured: value.configured === true
    };
  } catch {
    return null;
  }
}

function createMockBridge(): HubBridge & { control: HubMockControl } {
  const params = new URLSearchParams(window.location.search);
  const requested = (params.get('scenario') ?? 'default') as Scenario;
  const scenario = SCENARIOS.has(requested) ? requested : 'default';
  const requestedPairing = params.get('pairing') as PairingState | null;
  const pairingLink = params.get('pairing') === 'link';
  const delayMs = scenario === 'loading' ? 650 : 0;
  const calls: BridgeCall[] = [];
  const startedAtUnixMs = Date.now() - 2 * 60 * 60 * 1000 - 5 * 60 * 1000;
  let network: 'ok' | 'error' = scenario === 'network-error' ? 'error' : 'ok';
  let agents = demoAgents(scenario);
  let cloud = initialCloud(scenario);
  let recentErrors = initialRecentErrors(scenario);
  let pairingState: PairingState = 'waiting';
  let pairingDetail: string | null = null;
  let activePairing = false;
  let pendingPairing =
    requestedPairing && PAIRING_STATES.has(requestedPairing) && requestedPairing !== 'waiting'
      ? {
          state: requestedPairing,
          detail:
            requestedPairing === 'expired'
              ? 'This invitation is no longer valid.'
              : requestedPairing === 'paired'
                ? 'Device approved.'
                : requestedPairing === 'error'
                  ? 'Pairing failed while reading /Users/example/.whalerein/hub.sock (token=abc123).'
                  : null
        }
      : null;
  const persisted = params.has('scenario') ? null : readMockService();
  let service = persisted?.settings ?? initialServiceSettings(scenario);
  let configured = persisted?.configured ?? scenario !== 'unconfigured';
  let enrollmentState = 'idle';
  let enrollmentError: string | null = null;
  let enrollmentApprovalUrl = '';
  let sourceHoldRemaining = 0;
  let sourceHoldDelayMs = 0;
  let discoveryFailure = false;

  const ownerFixtures = params.get('owner') === 'devices';
  if (ownerFixtures) {
    agents = [{ ...stateToRuntime('ready', true), label: 'DSH · web' }, demoStudio()];
  }
  const ownerClients = ownerFixtures
    ? [
        {
          device_id: 'phone-1',
          display_name: 'Work phone',
          platform: 'iOS',
          connected_at: Date.now() - 60_000,
          last_activity: Date.now(),
          agents: [{ agent_id: agents[0]?.id ?? 'dsh-agent', name: 'DSH · web' }],
          sessions: 1,
          watches: 2
        },
        {
          device_id: 'tablet-2',
          display_name: 'Studio tablet',
          platform: 'Android',
          connected_at: Date.now() - 30_000,
          last_activity: Date.now(),
          agents: [{ agent_id: agents[1]?.id ?? 'codex-agent', name: 'Codex · Studio Mac' }],
          sessions: 2,
          watches: 1
        }
      ]
    : [];
  let clients = [...ownerClients];
  const revoked = new Set<string>();
  const claimFixture = {
    claim_id: 'claim-1',
    device_id: 'new-phone',
    display_name: 'New phone',
    platform: 'iOS',
    key_fingerprint: 'AABBCCDDEEFF0011',
    expires_at: Date.now() + 60_000
  };
  let ownerClaims: (typeof claimFixture)[] = [];
  let newGrant = false;

  function record(command: string, args?: Record<string, unknown>) {
    calls.push({ command, args, at: Date.now() });
  }

  function wait() {
    return new Promise((resolve) => setTimeout(resolve, delayMs));
  }

  /**
   * Source reads normally capture their response when they resolve. A held read
   * captures immediately and resolves later, which is how overlapping poll
   * responses and an in-flight refresh can be replayed in a test.
   */
  async function respondWithSource<T>(capture: () => T): Promise<T> {
    if (sourceHoldRemaining > 0) {
      sourceHoldRemaining -= 1;
      const response = capture();
      await new Promise((resolve) => setTimeout(resolve, sourceHoldDelayMs));
      ensureNetwork();
      return response;
    }
    await wait();
    ensureNetwork();
    return capture();
  }

  function ensureNetwork() {
    if (network === 'error') {
      throw new HubBridgeError(
        'WhaleRein Hub could not reach its local service at /Users/example/.whalerein/hub.sock (token=abc123).'
      );
    }
  }

  function controlsWire() {
    return agents
      .filter((agent) => !agent.snapshotOnly)
      .map((agent) => ({
        id: agent.id,
        product: agent.product,
        label: agent.label,
        status: agent.status,
        remoteEnabled: agent.remoteEnabled,
        canToggle: agent.canToggle,
        readOnly: agent.readOnly,
        detail: agent.detail,
        capabilities: [...agent.capabilities],
        agentId: agent.runtime ? agent.id : null,
        profile: agent.runtime ? 'default' : null,
        clients: ownerFixtures ? 1 : 0,
        appServer: agent.appServer
      }));
  }

  function cloneControls() {
    return projectSourceControls(controlsWire());
  }

  function snapshotWire(): Record<string, unknown> {
    const now = Date.now();
    const sources = agents
      .filter((agent) => agent.runtime !== null)
      .map((agent) => ({
        product: agent.product,
        name: agent.label,
        state: agent.runtime,
        channels: agent.runtime === 'attached' ? 1 : 0,
        watches: agent.runtime === 'attached' ? 1 : 0,
        last_attached_unix_ms: agent.runtime === 'attached' ? now - 60_000 : null,
        last_error: agent.lastError ?? null
      }));
    const channels = sources
      .filter((source) => source.state === 'attached')
      .map((source, index) => ({
        id: `channel-${index + 1}`,
        source: source.product,
        state: 'open',
        watches: 1,
        opened_unix_ms: now - 60_000,
        last_activity_unix_ms: now - 10_000
      }));
    const watches = channels.map((channel, index) => ({
      id: `watch-${index + 1}`,
      channel: channel.id,
      source: channel.source,
      state: 'active',
      replacements: 0,
      started_unix_ms: now - 50_000
    }));
    return {
      schema_version: 2,
      generated_at_unix_ms: now,
      started_at_unix_ms: startedAtUnixMs,
      build: {
        name: 'whalerein-hub',
        version: '0.1.0',
        target: 'aarch64-macos',
        profile: 'debug',
        git_commit: 'deadbeef'
      },
      cloud: {
        state: cloud.state,
        authority: cloud.authority,
        reconnects: cloud.reconnects,
        last_ready_unix_ms: cloud.state === 'ready' ? now - 60_000 : null,
        last_error: cloud.lastError
      },
      sources,
      channels,
      watches,
      recent_errors: recentErrors
    };
  }

  function cloneService(): ServiceSettings {
    return { ...service };
  }

  function persistService() {
    try {
      window.sessionStorage.setItem(
        MOCK_SERVICE_KEY,
        JSON.stringify({ settings: service, configured })
      );
    } catch {
      // Persistence is optional in the test harness.
    }
  }

  function activeModeFromConfigured(): ServiceMode {
    return service.configuredMode === 'cloud' ? 'cloud' : 'standalone';
  }

  const bridge: HubBridge = {
    async runtimeSnapshot() {
      record('runtime_snapshot');
      return respondWithSource(() => projectRuntimeSnapshot(snapshotWire()));
    },
    async ownerSnapshot() {
      record('owner_snapshot');
      ensureNetwork();
      return projectOwnerSnapshot({
        clients,
        paired_devices: [
          ...ownerClients.map((client) => ({
            ...client,
            connected: clients.some((row) => row.device_id === client.device_id),
            revoked: revoked.has(client.device_id)
          })),
          ...(newGrant ? [{ ...claimFixture, connected: false, revoked: false }] : [])
        ],
        pairing_requests: ownerClaims
      });
    },
    async ownerAgentIncarnation(agentId) {
      record('owner_agent_incarnation', { agentId });
      return projectIncarnation({
        current_instance_id: 'incarnation-1',
        endpoint: 'Local socket',
        started_at_unix_ms: startedAtUnixMs
      });
    },
    async disconnectDevice(deviceId) {
      record('disconnect_device', { deviceId });
      clients = clients.filter((row) => row.device_id !== deviceId);
    },
    async revokeDevice(deviceId) {
      record('revoke_device', { deviceId });
      revoked.add(deviceId);
      clients = clients.filter((row) => row.device_id !== deviceId);
    },
    async decidePairing(claimId, approve) {
      record('decide_pairing', { claimId, approve });
      ownerClaims = ownerClaims.filter((row) => row.claim_id !== claimId);
      if (approve) {
        newGrant = true;
        pairingState = 'paired';
      }
    },
    async diagnosticsEndpoint() {
      record('diagnostics_endpoint');
      await wait();
      ensureNetwork();
      return projectDiagnosticsEndpoint({
        endpoint: scenario === 'no-diagnostics' ? null : MOCK_DIAGNOSTICS_ENDPOINT
      });
    },
    async serviceSettings() {
      record('service_settings');
      await wait();
      ensureNetwork();
      return cloneService();
    },
    async setServiceMode(mode, cloudEnvironment) {
      record('set_service_mode', { mode, cloudEnvironment });
      await wait();
      ensureNetwork();
      const modeChanged = mode !== service.mode;
      const environmentChanged = mode === 'cloud' && cloudEnvironment !== service.cloudEnvironment;
      service.cloudEnvironment = cloudEnvironment;
      service.configuredMode = mode;
      configured = true;
      if (modeChanged || environmentChanged) service.restartRequired = true;
      if (modeChanged) service.enrolled = false;
      persistService();
      return cloneService();
    },
    async beginCloudEnrollment(cloudEnvironment) {
      record('begin_cloud_enrollment', { cloudEnvironment });
      await wait();
      ensureNetwork();
      if (scenario === 'enrollment-error') {
        enrollmentState = 'error';
        enrollmentError = 'Cloud enrollment is not available for this Hub build.';
        return {
          approvalUrl: '',
          state: enrollmentState,
          error: enrollmentError
        };
      }
      enrollmentState = 'waiting';
      enrollmentError = null;
      enrollmentApprovalUrl = `https://console.test/enroll?environment=${cloudEnvironment}&state=test-state`;
      return {
        approvalUrl: enrollmentApprovalUrl,
        state: enrollmentState
      };
    },
    async cloudEnrollmentStatus() {
      record('cloud_enrollment_status');
      await wait();
      ensureNetwork();
      if (enrollmentState === 'approved') {
        service.enrolled = true;
        // The real Host persists the credential and requires a restart before
        // the Cloud connection becomes active.
        service.restartRequired = true;
        persistService();
      }
      return {
        state: enrollmentState,
        approvalUrl: enrollmentApprovalUrl || undefined,
        error: enrollmentError ?? undefined
      };
    },
    async restartHub() {
      record('restart_hub_app');
      await wait();
      ensureNetwork();
      service.mode = activeModeFromConfigured();
      service.configuredMode = service.mode;
      service.restartRequired = false;
      configured = true;
      if (service.mode === 'cloud' && service.enrolled) {
        cloud = {
          state: 'ready',
          authority: 'cloud:northwind:design',
          lastError: null,
          reconnects: cloud.reconnects
        };
      } else {
        cloud = {
          state: 'disabled',
          authority: 'Studio Mac',
          lastError: null,
          reconnects: 0
        };
      }
      persistService();
    },
    async openExternalUrl(url) {
      record('open_external_url', { url });
      ensureNetwork();
    },
    async listSources() {
      record('list_sources');
      if (discoveryFailure) throw new HubBridgeError('Agent discovery failed');
      return respondWithSource(() => cloneControls());
    },
    async applyDshAppServer(id) {
      record('apply_dsh_app_server', { id });
      const agent = agents.find((entry) => entry.id === id && entry.appServer?.repairable);
      if (!agent?.appServer) throw new HubBridgeError('This DSH profile cannot be repaired.');
      agent.appServer = {
        ...agent.appServer,
        state: 'restart',
        detail: null,
        repairable: false
      };
      agent.status = 'needsRestart';
      return { sources: cloneControls(), restartRequired: true };
    },
    async connectCodex(id) {
      record('connect_codex', { id });
      if (
        scenario === 'codex-setup' &&
        !agents.some((agent) => agent.id === id && agent.canToggle)
      ) {
        return {
          state: 'setup',
          running: true,
          automatic: true,
          cliCommand: "codex app-server daemon start && codex --remote 'unix:///test/socket'",
          desktopCommand:
            "open --env 'CODEX_APP_SERVER_WS_URL=ws+unix:///test/socket:/rpc' /Applications/ChatGPT.app",
          serverCommand: null
        };
      }
      const agent = agents.find((entry) => entry.id === id);
      if (agent) {
        agent.remoteEnabled = true;
        agent.status = 'ready';
        agent.runtime = 'attached';
      }
      return { state: 'connected', sources: cloneControls() };
    },
    async restartCodexClient(id, client) {
      record('restart_codex_client', { id, client });
      const agent = agents.find((entry) => entry.id === id);
      if (agent) {
        agent.status = 'off';
        agent.canToggle = true;
      }
    },
    async setSourceRemoteEnabled(id, enabled) {
      record('set_source_remote_enabled', { id, enabled });
      await new Promise((resolve) => setTimeout(resolve, 140));
      ensureNetwork();
      const agent = agents.find((item) => item.id === id);
      if (!agent) {
        throw new HubBridgeError(
          'This agent is no longer available. Refresh agents and try again.'
        );
      }
      if (!agent.canToggle) {
        throw new HubBridgeError('Remote control is not available for this agent right now.');
      }
      if (enabled) {
        if (scenario === 'needsSetupRestart' && agent.runtime === null) {
          // Installing into this agent needs a restart before the switch can
          // report on, matching the backend's needsRestart outcome.
          agent.remoteEnabled = false;
          agent.canToggle = false;
          agent.status = 'needsRestart';
          agent.detail = RESTART_DETAIL;
          return cloneControls();
        }
        if (agent.runtime === null) agent.runtime = 'attached';
        agent.status = 'ready';
        agent.remoteEnabled = true;
        // A discovered registration key becomes the public id after the first
        // successful enable; the row must survive that identity change.
        if (agent.publicId && agent.id !== agent.publicId) agent.id = agent.publicId;
      } else {
        agent.remoteEnabled = false;
        if (agent.runtime === 'attached') agent.status = 'off';
        if (agent.runtime === 'offline') {
          agent.status = 'notRunning';
          agent.canToggle = false;
        }
      }
      return cloneControls();
    },
    async beginStandalonePairing() {
      record('begin_standalone_pairing');
      await wait();
      ensureNetwork();
      activePairing = true;
      pairingState = pendingPairing?.state ?? 'waiting';
      pairingDetail = pendingPairing?.detail ?? null;
      pendingPairing = null;
      return {
        invitation: pairingLink
          ? 'whalerein://pair?invitation=0123456789abcdef0123456789abcdef&secret=deadbeefcafebabe0123456789abcdef'
          : 'WRH-4K7P-9Q2M',
        fingerprint: '4F2A9C1D77B03E58',
        expiresAtUnixMs:
          pairingState === 'expired' ? Date.now() - 1000 : Date.now() + 10 * 60 * 1000
      };
    },
    async cancelStandalonePairing() {
      record('cancel_standalone_pairing');
      ensureNetwork();
      activePairing = false;
      pairingState = 'idle';
      pairingDetail = null;
    },
    async pairingStatus() {
      record('pairing_status');
      ensureNetwork();
      if (!activePairing) return { state: 'idle', detail: null };
      return { state: pairingState, detail: safeText(pairingDetail, 200) || null };
    },
    async beginCloudRecovery() {
      return { approvalUrl: 'https://console.test/recover', status: 'waiting', error: null };
    },
    async cloudRecoveryStatus() {
      return { approvalUrl: '', status: 'idle', error: null };
    },
    async openPairingWindow() {
      record('open_pairing_window');
      window.location.hash = '#/pairing';
    },
    async closeWindow(label) {
      const target = label ?? (window.location.hash.includes('pairing') ? 'pairing' : 'settings');
      record('close_window', { label: target });
      window.dispatchEvent(new CustomEvent(HUB_WINDOW_CLOSED_EVENT));
    },
    async quitHub() {
      record('quit_hub');
      window.dispatchEvent(new CustomEvent(HUB_WINDOW_CLOSED_EVENT));
    },
    async submitDeviceInvitation(invitation) {
      record('submit_device_invitation', { invitation });
      ensureNetwork();
      const code = invitation.trim();
      if (!/^[A-Za-z0-9-]{4,64}$/.test(code)) {
        throw new HubBridgeError('That invitation does not match the expected format.');
      }
      if (!activePairing) {
        activePairing = true;
        pairingState = 'waiting';
      }
      pairingState = 'paired';
      pairingDetail = 'Device approved.';
    }
  };

  const control: HubMockControl = {
    calls,
    finishPairingClaim() {
      ownerClaims = [claimFixture];
    },
    setPairingState(state, detail = null) {
      activePairing = true;
      pairingState = state;
      pairingDetail = detail;
    },
    setEnrollmentState(state, error = null) {
      enrollmentState = state;
      enrollmentError = error;
    },
    setCloudState(state, message = null) {
      cloud = {
        ...cloud,
        state,
        lastError: message
          ? {
              code: 'cloud_state_changed',
              layer: 'cloud',
              traceId: 'trace-cloud-state-changed',
              message,
              atUnixMs: Date.now()
            }
          : null
      };
    },
    setCodexSocketReady() {
      const agent = agents.find((entry) => entry.id === 'codex-local');
      if (agent) {
        agent.status = 'off';
        agent.canToggle = true;
      }
    },
    setDshControlOffline() {
      const agent = agents.find((entry) => entry.id === 'external-agent');
      if (agent) agent.status = 'notRunning';
    },
    setNetwork(state) {
      network = state;
    },
    setDiscoveryFailure(enabled) {
      discoveryFailure = enabled;
    },
    setExternalPresence(agent, device) {
      agents = agents.filter((entry) => entry.id !== 'external-agent');
      clients = clients.filter((entry) => entry.device_id !== 'external-device');
      if (agent) {
        agents.push({
          ...stateToRuntime('ready', true),
          id: 'external-agent',
          label: 'DSH · External profile'
        });
      }
      if (device && ownerClients[0]) {
        clients.push({
          ...ownerClients[0],
          device_id: 'external-device',
          display_name: 'External device'
        });
      }
    },
    holdNextSourceResponses(count, delayMs = 1000) {
      sourceHoldRemaining = Math.max(0, Math.trunc(count));
      sourceHoldDelayMs = Math.max(0, Math.trunc(delayMs));
    },
    resetCalls() {
      calls.length = 0;
    }
  };

  window.__whaleReinHubMock = control;
  return Object.assign(bridge, { control });
}

const tauriRuntime =
  typeof window !== 'undefined' && Boolean((window as Window).__TAURI_INTERNALS__);
const mock = tauriRuntime ? null : createMockBridge();

export const isTauriRuntime = tauriRuntime;
export const bridge: HubBridge = mock ?? createTauriBridge();
