import { invoke } from '@tauri-apps/api/core';

/** The only window-facing service contract. No credentials, paths or endpoints cross it. */
export type HubMode = 'cloud' | 'standalone' | null;
export type ServiceMode = 'standalone' | 'cloud';
export type CloudEnvironment = 'local' | 'staging' | 'production';
export type PairingState = 'idle' | 'waiting' | 'paired' | 'expired' | 'error';
export type SourceStatus =
  'ready' | 'off' | 'notRunning' | 'needsSetup' | 'needsRestart' | 'unsupported' | 'error';

export interface HubStatus {
  mode: HubMode;
  authorityLabel: string | null;
  enrolled: boolean;
  protocolVersion: number;
  version: string;
  available: boolean;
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
 * One agent the owner can control from another device. `status` and
 * `remoteEnabled` are display-safe projections; `detail` is a short,
 * user-facing reason and never a path, endpoint or credential.
 */
export interface Source {
  id: string;
  product: string;
  label: string;
  status: SourceStatus;
  remoteEnabled: boolean;
  canToggle: boolean;
  detail: string | null;
  capabilities: string[];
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

export interface HubBridge {
  status(): Promise<HubStatus>;
  serviceSettings(): Promise<ServiceSettings>;
  setServiceMode(mode: ServiceMode, cloudEnvironment: CloudEnvironment): Promise<ServiceSettings>;
  beginCloudEnrollment(cloudEnvironment: CloudEnvironment): Promise<CloudEnrollmentStart>;
  cloudEnrollmentStatus(): Promise<CloudEnrollmentStatus>;
  restartHub(): Promise<void>;
  openExternalUrl(url: string): Promise<void>;
  listSources(): Promise<Source[]>;
  setSourceRemoteEnabled(id: string, enabled: boolean): Promise<Source[]>;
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
  setEnrollmentState(state: string, error?: string | null): void;
  setNetwork(state: 'ok' | 'error'): void;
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

const MODES = new Set<HubMode>(['cloud', 'standalone']);
const SERVICE_MODES = new Set<ServiceMode>(['cloud', 'standalone']);
const CLOUD_ENVIRONMENTS = new Set<CloudEnvironment>(['local', 'staging', 'production']);
const SOURCE_STATUSES = new Set<SourceStatus>([
  'ready',
  'off',
  'notRunning',
  'needsSetup',
  'needsRestart',
  'unsupported',
  'error'
]);
const PAIRING_STATES = new Set<PairingState>(['idle', 'waiting', 'paired', 'expired', 'error']);
const RECOVERY_STATES = new Set<CloudRecovery['status']>([
  'idle',
  'waiting',
  'recovered',
  'failed'
]);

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

function projectStatus(raw: unknown): HubStatus {
  const value = (raw ?? {}) as Record<string, unknown>;
  const mode = MODES.has(value.mode as HubMode) ? (value.mode as HubMode) : null;
  const protocol = Number(value.protocolVersion);
  return {
    mode,
    authorityLabel: safeText(value.authorityLabel, 80) || null,
    enrolled: value.enrolled === true,
    protocolVersion: Number.isFinite(protocol) && protocol >= 0 ? Math.trunc(protocol) : 0,
    version: safeText(value.version, 40) || 'unknown',
    // Older backends do not report this field; a running service is the safe default.
    available: value.available !== false
  };
}

function projectSource(raw: unknown): Source | null {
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
    status: SOURCE_STATUSES.has(value.status as SourceStatus)
      ? (value.status as SourceStatus)
      : 'error',
    remoteEnabled: value.remoteEnabled === true,
    canToggle: value.canToggle === true,
    detail: safeText(value.detail, 200) || null,
    capabilities
  };
}

function projectSources(raw: unknown): Source[] {
  if (!Array.isArray(raw)) return [];
  return raw.map(projectSource).filter((source): source is Source => source !== null);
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

function createTauriBridge(): HubBridge {
  return {
    async status() {
      return projectStatus(await invoke<unknown>('hub_status'));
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
      return projectSources(await invoke<unknown>('list_sources'));
    },
    async setSourceRemoteEnabled(id, enabled) {
      return projectSources(await invoke<unknown>('set_source_remote_enabled', { id, enabled }));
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
  | 'cloud'
  | 'cloud-unenrolled'
  | 'cloud-restart'
  | 'enrollment-error'
  | 'unconfigured'
  | 'empty'
  | 'loading'
  | 'network-error';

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
  'cloud',
  'cloud-unenrolled',
  'cloud-restart',
  'enrollment-error',
  'unconfigured',
  'empty',
  'loading',
  'network-error'
]);

const STATUS_SCENARIOS = new Set<Scenario>([
  'ready',
  'off',
  'notRunning',
  'needsSetup',
  'needsRestart',
  'unsupported',
  'error'
]);

function cloneSource(source: Source): Source {
  return { ...source, capabilities: [...source.capabilities] };
}

function demoStudio(): Source {
  return {
    id: 'codex_studio',
    product: 'Codex',
    label: 'Codex · Studio Mac',
    status: 'ready',
    remoteEnabled: true,
    canToggle: true,
    detail: null,
    capabilities: ['turns', 'approvals', 'sessions']
  };
}

function demoFocus(status: SourceStatus): Source {
  switch (status) {
    case 'notRunning':
      return {
        id: 'codex_office',
        product: 'Codex',
        label: 'Codex · Office CLI',
        status,
        remoteEnabled: false,
        canToggle: false,
        detail: 'Start this agent first.',
        capabilities: []
      };
    case 'unsupported':
      return {
        id: 'preview_agent',
        product: 'Preview agent',
        label: 'Preview agent · unsupported build',
        status,
        remoteEnabled: false,
        canToggle: false,
        detail: 'This agent type is not supported yet.',
        capabilities: []
      };
    case 'error':
      return {
        id: 'dsh_3080',
        product: 'DSH',
        label: 'DSH · web · :3080',
        status,
        remoteEnabled: false,
        canToggle: false,
        detail: 'This agent stopped responding. Check that it is running, then try again.',
        capabilities: []
      };
    default:
      return {
        id: 'dsh_3080',
        product: 'DSH',
        label: 'DSH · web · :3080',
        status,
        remoteEnabled: status === 'ready',
        canToggle: status === 'ready' || status === 'off' || status === 'needsSetup',
        detail:
          status === 'needsRestart'
            ? 'Quit and reopen this agent to finish setup. Restarting WhaleRein Hub is not enough.'
            : null,
        capabilities: status === 'ready' ? ['sessions', 'steer'] : []
      };
  }
}

function baseSources(): Source[] {
  return [
    demoStudio(),
    {
      id: 'dsh_default',
      product: 'DSH',
      label: 'DSH · Default profile',
      status: 'off',
      remoteEnabled: false,
      canToggle: true,
      detail: null,
      capabilities: ['sessions', 'history']
    },
    {
      id: 'dsh_3080',
      product: 'DSH',
      label: 'DSH · web · :3080',
      status: 'needsSetup',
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
      remoteEnabled: false,
      canToggle: false,
      detail:
        'Quit and reopen this agent to finish setup. Restarting WhaleRein Hub is not enough.',
      capabilities: []
    },
    {
      id: 'codex_annex',
      product: 'Codex',
      label: 'Codex · Annex Mac',
      status: 'error',
      remoteEnabled: false,
      canToggle: false,
      detail: 'This agent stopped responding. Check that it is running, then try again.',
      capabilities: []
    },
    {
      id: 'codex_cli',
      product: 'Codex',
      label: 'Codex · Office CLI',
      status: 'notRunning',
      remoteEnabled: false,
      canToggle: false,
      detail: 'Start this agent first.',
      capabilities: []
    },
    {
      id: 'dsh_legacy',
      product: 'DSH',
      label: 'DSH · Legacy profile',
      status: 'notRunning',
      remoteEnabled: true,
      canToggle: true,
      detail: 'Start this agent first.',
      capabilities: []
    },
    {
      id: 'preview_agent',
      product: 'Preview agent',
      label: 'Preview agent · unsupported build',
      status: 'unsupported',
      remoteEnabled: false,
      canToggle: false,
      detail: 'This agent type is not supported yet.',
      capabilities: []
    }
  ];
}

function demoSources(scenario: Scenario): Source[] {
  if (scenario === 'empty') return [];
  if (scenario === 'needsSetupRestart') {
    return [demoStudio(), demoFocus('needsSetup')].map(cloneSource);
  }
  if (scenario === 'inactive') {
    return [demoFocus('notRunning'), demoFocus('unsupported')].map(cloneSource);
  }
  if (STATUS_SCENARIOS.has(scenario)) {
    const status = scenario as SourceStatus;
    return [demoStudio(), demoFocus(status)].map(cloneSource);
  }
  const sources = baseSources().map(cloneSource);
  if (
    scenario === 'cloud' ||
    scenario === 'cloud-unenrolled' ||
    scenario === 'cloud-restart' ||
    scenario === 'enrollment-error'
  ) {
    for (const source of sources) {
      if (source.id === 'codex_studio') source.label = 'Codex · Design workstation';
      if (source.id === 'codex_workshop') source.label = 'Codex · Office iMac';
      if (source.id === 'codex_cli') source.label = 'Codex · Office CLI';
    }
  }
  return sources;
}

function initialServiceSettings(scenario: Scenario): ServiceSettings {
  if (scenario === 'cloud') {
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

const MOCK_SERVICE_KEY = 'whalerein-hub.mock-service';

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
  let network: 'ok' | 'error' = scenario === 'network-error' ? 'error' : 'ok';
  let available = scenario !== 'unavailable';
  let sources = demoSources(scenario);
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

  function record(command: string, args?: Record<string, unknown>) {
    calls.push({ command, args, at: Date.now() });
  }

  function wait() {
    return new Promise((resolve) => setTimeout(resolve, delayMs));
  }

  function ensureNetwork() {
    if (network === 'error') {
      throw new HubBridgeError(
        'WhaleRein Hub could not reach its local service at /Users/example/.whalerein/hub.sock (token=abc123).'
      );
    }
  }

  function cloneSources() {
    return sources.map(cloneSource);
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

  function currentStatus(): HubStatus {
    const mode = available && configured ? service.mode : null;
    return {
      mode,
      authorityLabel:
        mode === 'cloud'
          ? 'Northwind Studio · Design'
          : mode === 'standalone'
            ? 'Studio Mac'
            : null,
      enrolled: mode === null ? false : service.enrolled,
      protocolVersion: 1,
      version: '0.1.0',
      available
    };
  }

  function activeModeFromConfigured(): ServiceMode {
    return service.configuredMode === 'cloud' ? 'cloud' : 'standalone';
  }

  const bridge: HubBridge = {
    async status() {
      record('hub_status');
      await wait();
      ensureNetwork();
      return currentStatus();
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
      persistService();
    },
    async openExternalUrl(url) {
      record('open_external_url', { url });
      ensureNetwork();
    },
    async listSources() {
      record('list_sources');
      await wait();
      ensureNetwork();
      return cloneSources();
    },
    async setSourceRemoteEnabled(id, enabled) {
      record('set_source_remote_enabled', { id, enabled });
      await new Promise((resolve) => setTimeout(resolve, 140));
      ensureNetwork();
      const source = sources.find((item) => item.id === id);
      if (!source) {
        throw new HubBridgeError(
          'This agent is no longer available. Refresh agents and try again.'
        );
      }
      if (!source.canToggle) {
        throw new HubBridgeError('Remote control is not available for this agent right now.');
      }
      if (enabled) {
        if (
          source.status !== 'ready' &&
          source.status !== 'off' &&
          source.status !== 'needsSetup'
        ) {
          throw new HubBridgeError(
            'Remote control could not be turned on for this agent. Try again.'
          );
        }
        if (scenario === 'needsSetupRestart' && source.status === 'needsSetup') {
          // Installing into this agent needs a restart before the switch can
          // report on, matching the backend's needsRestart outcome.
          source.status = 'needsRestart';
          source.remoteEnabled = false;
          source.canToggle = false;
          source.detail =
          'Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough.';
          return cloneSources();
        }
        source.status = 'ready';
        source.remoteEnabled = true;
      } else {
        source.remoteEnabled = false;
        if (source.status === 'ready') source.status = 'off';
        if (source.status === 'notRunning') source.canToggle = false;
      }
      return cloneSources();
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
    setPairingState(state, detail = null) {
      activePairing = true;
      pairingState = state;
      pairingDetail = detail;
    },
    setEnrollmentState(state, error = null) {
      enrollmentState = state;
      enrollmentError = error;
    },
    setNetwork(state) {
      network = state;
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
