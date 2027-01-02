export type ServiceMode = 'standalone' | 'cloud';
export type BuildChannel = 'dev' | 'preview' | 'prod';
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
  buildChannel: BuildChannel;
  cloudEnvironment: CloudEnvironment;
  allowEnvironmentSelection: boolean;
  accountEmail: string | null;
  standaloneRelay: string | null;
  /** `service.json` still holds a deprecated host:port relay and no server. */
  legacyStandaloneRelay: boolean;
  /** The self-hosted server this Hub is enrolled with, when Standalone is bound. */
  standalone: StandaloneServerInfo | null;
  hostName: string | null;
  hostId: string | null;
  fingerprint: string | null;
  error?: string;
}

/**
 * Projection of the persisted `StandaloneServerConfig`. The enroll token is
 * never persisted and therefore never carried here.
 */
export interface StandaloneServerInfo {
  accessOrigin: string;
  displayName: string;
  hostId: string;
  authorityId: string | null;
  caConfigured: boolean;
}

/** Result of `parse_standalone_enroll_uri`. The token itself never crosses this boundary. */
export interface EnrollUriInfo {
  accessOrigin: string;
  hasToken: boolean;
  isInsecureHttp: boolean;
  isValid: boolean;
}

export type EnrollStepId = 'transport' | 'token' | 'ws';
export type EnrollStepStatus = 'ok' | 'failed' | 'skipped';

/** One result card of the three-step enrollment diagnostic. */
export interface EnrollStep {
  id: EnrollStepId;
  status: EnrollStepStatus;
  code: string | null;
  message: string;
}

export interface EnrollServerInput {
  enrollUri: string;
  displayName: string;
  caPem?: string;
}

/**
 * `enroll_standalone_server` outcome. `server` is non-null only when all three
 * steps passed and the Hub persisted the self-hosted server configuration.
 */
export interface EnrollResult {
  steps: EnrollStep[];
  server: ServiceSettings | null;
}

export interface SignInView {
  state: 'idle' | 'waiting' | 'signedIn' | 'expired' | 'error';
  url: string | null;
  error: string | null;
}

/**
 * App Server plugin health reported per product. `unsupported` means the
 * product cannot host the App Server on this device (missing binary or an
 * unsupported platform); its `detail` explains which.
 */
export type AppServerState =
  'missing' | 'update' | 'restart' | 'unhealthy' | 'conflict' | 'unsupported' | 'ready';

export interface AppServerHealth {
  state: AppServerState;
  bundledVersion: string;
  installedVersion: string | null;
  runningVersion: string | null;
  detail: string | null;
  repairable: boolean;
}

/** @deprecated App Server health is product-generic; use `AppServerHealth`. */
export type DshAppServerHealth = AppServerHealth;

export interface AppServerSetup {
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
  detail: string | null;
  agentId: string | null;
  profile: string | null;
  clients: number;
  conflict: boolean;
  appServer: AppServerHealth | null;
}

interface OwnerClient {
  deviceId: string;
  displayName: string;
  platform: string;
  connectedAt: number | null;
  lastActivity: number | null;
  agents: { agentId: string; name: string }[];
  sessions: number;
  watches: number;
}

interface OwnerPairedDevice {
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
  /** The canonical runtime projection built for this same owner read. */
  runtime: RuntimeSnapshot;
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

/**
 * Window-facing Hub operations. Keep the native and fixture bridges on this
 * contract so a browser scenario exercises the same calls as the tray window.
 * Responses should expose only fields the windows need.
 */
export interface HubBridge {
  runtimeSnapshot(): Promise<RuntimeSnapshot>;
  ownerSnapshot(): Promise<OwnerSnapshot>;
  ownerAgentIncarnation(agentId: string): Promise<AgentIncarnation | null>;
  disconnectDevice(deviceId: string): Promise<void>;
  revokeDevice(deviceId: string): Promise<void>;
  diagnosticsEndpoint(): Promise<DiagnosticsEndpoint>;
  serviceSettings(): Promise<ServiceSettings>;
  switchServiceMode(mode: ServiceMode, cloudEnvironment: CloudEnvironment): Promise<void>;
  /** Retained for downgrade compatibility; the relay form no longer calls it. */
  setStandaloneRelay(address: string): Promise<void>;
  parseStandaloneEnrollUri(raw: string): Promise<EnrollUriInfo>;
  enrollStandaloneServer(input: EnrollServerInput): Promise<EnrollResult>;
  updateStandaloneDisplayName(name: string): Promise<void>;
  disconnectStandaloneServer(): Promise<void>;
  beginCloudSignIn(): Promise<void>;
  cancelCloudSignIn(): Promise<void>;
  signInStatus(): Promise<SignInView>;
  signOutCloud(): Promise<void>;
  confirmNative(title: string, message: string): Promise<boolean>;
  onStateChanged(refresh: () => void): Promise<() => void>;
  openAdvancedWindow(): Promise<void>;
  exportDiagnostics(): Promise<boolean>;
  openLogsFolder(): Promise<void>;
  openExternalUrl(url: string): Promise<void>;
  listSources(): Promise<SourceControl[]>;
  applyDshAppServer(id: string): Promise<AppServerSetup>;
  applyOpenCodeAppServer(id: string): Promise<AppServerSetup>;
  reinstallAppServer(product: 'dsh' | 'opencode', id: string): Promise<AppServerSetup>;
  uninstallAppServer(product: 'dsh' | 'opencode', id: string): Promise<AppServerSetup>;
  setSourceRemoteEnabled(id: string, enabled: boolean): Promise<SourceControl[]>;
  beginStandalonePairing(): Promise<PairingInfo>;
  cancelStandalonePairing(): Promise<void>;
  pairingStatus(): Promise<PairingStatus>;
  openPairingWindow(): Promise<void>;
  closeWindow(label?: 'settings' | 'pairing' | 'advanced'): Promise<void>;
}

export const HUB_STATE_CHANGED = 'hub-state-changed';
export const HUB_WINDOW_CLOSED_EVENT = 'whalerein:hub-window-closed';

export class HubBridgeError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'HubBridgeError';
  }
}
