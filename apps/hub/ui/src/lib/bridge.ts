import { invoke } from '@tauri-apps/api/core';

/** The only window-facing service contract. No credentials, paths or endpoints cross it. */
export type HubMode = 'cloud' | 'standalone' | null;
export type ServiceMode = 'standalone' | 'cloud';
export type CloudEnvironment = 'local' | 'staging' | 'production';
export type InstallState = 'installed' | 'installedWithoutPlugin' | 'unsupported' | 'notInstalled';
export type Availability = 'online' | 'offline' | 'stale';
export type PairingState = 'idle' | 'waiting' | 'paired' | 'expired' | 'error';

export interface HubStatus {
  mode: HubMode;
  authorityLabel: string | null;
  enrolled: boolean;
  protocolVersion: number;
  version: string;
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

export interface Source {
  registration: string;
  product: string;
  label: string;
  profile?: string | null;
  install: InstallState;
  live: boolean;
  attached: boolean;
  checked: boolean;
  availability: Availability;
  capabilities: string[];
}

export interface DshInstallResult {
  state: 'installed' | 'unsupported';
  detail?: string | null;
  restartRequired: boolean;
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
  refreshSources(): Promise<Source[]>;
  setChecked(registration: string, checked: boolean): Promise<void>;
  attachSource(registration: string): Promise<void>;
  installDshPlugin(profile: string): Promise<DshInstallResult>;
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
const INSTALL_STATES = new Set<InstallState>([
  'installed',
  'installedWithoutPlugin',
  'unsupported',
  'notInstalled'
]);
const AVAILABILITIES = new Set<Availability>(['online', 'offline', 'stale']);
const PAIRING_STATES = new Set<PairingState>(['idle', 'waiting', 'paired', 'expired', 'error']);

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
    approvalUrl:
      typeof value.approvalUrl === 'string' ? value.approvalUrl.trim().slice(0, 2048) : '',
    state: safeText(value.state, 32).toLowerCase() || 'waiting',
    error: safeText(value.error, 200) || undefined
  };
}

function projectEnrollmentStatus(raw: unknown): CloudEnrollmentStatus {
  const value = (raw ?? {}) as Record<string, unknown>;
  return {
    state: safeText(value.state, 32).toLowerCase() || 'waiting',
    approvalUrl:
      typeof value.approvalUrl === 'string' && value.approvalUrl.trim()
        ? value.approvalUrl.trim().slice(0, 2048)
        : undefined,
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
    version: safeText(value.version, 40) || 'unknown'
  };
}

function projectSource(raw: unknown): Source | null {
  if (!raw || typeof raw !== 'object') return null;
  const value = raw as Record<string, unknown>;
  const registration = typeof value.registration === 'string' ? value.registration.trim() : '';
  if (!registration || registration.length > 256) return null;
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
    registration,
    product: safeText(value.product, 40) || 'Agent',
    label: safeText(value.label, 80) || 'Unnamed source',
    profile:
      typeof value.profile === 'string' && /^[A-Za-z0-9._-]{1,64}$/.test(value.profile.trim())
        ? value.profile.trim()
        : null,
    install: INSTALL_STATES.has(value.install as InstallState)
      ? (value.install as InstallState)
      : 'unsupported',
    live: value.live === true,
    attached: value.attached === true,
    checked: value.checked === true,
    availability: AVAILABILITIES.has(value.availability as Availability)
      ? (value.availability as Availability)
      : 'offline',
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
    async refreshSources() {
      return projectSources(await invoke<unknown>('refresh_sources'));
    },
    async setChecked(registration, checked) {
      await invoke('set_checked', { registration, checked });
    },
    async attachSource(registration) {
      await invoke('attach_source', { registration });
    },
    async installDshPlugin(profile) {
      const value = await invoke<Record<string, unknown>>('install_dsh_plugin', { profile });
      return {
        state: value.state === 'unsupported' ? 'unsupported' : 'installed',
        detail: typeof value.detail === 'string' ? value.detail : null,
        restartRequired: value.restartRequired === true
      };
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
      return await invoke<CloudRecovery>('begin_cloud_recovery');
    },
    async cloudRecoveryStatus() {
      return await invoke<CloudRecovery>('cloud_recovery_status');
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
  | 'cloud'
  | 'cloud-unenrolled'
  | 'enrollment-error'
  | 'unpaired'
  | 'unconfigured'
  | 'empty'
  | 'offline'
  | 'error'
  | 'loading';

const BASE_SOURCES: Source[] = [
  {
    registration: 'reg_codex_studio',
    product: 'Codex',
    label: 'Codex · Studio Mac',
    install: 'installed',
    live: true,
    attached: false,
    checked: true,
    availability: 'online',
    capabilities: ['turns', 'approvals', 'questions', 'fork', 'models']
  },
  {
    registration: 'reg_dsh_default',
    product: 'DSH Web',
    label: 'DSH Web · Default profile',
    install: 'installedWithoutPlugin',
    live: true,
    attached: false,
    checked: false,
    availability: 'online',
    capabilities: ['sessions', 'history', 'steer']
  },
  {
    registration: 'reg_dsh_running',
    product: 'DSH Web',
    label: 'DSH · web · :3080',
    profile: 'web',
    install: 'installedWithoutPlugin',
    live: false,
    attached: false,
    checked: false,
    availability: 'offline',
    capabilities: []
  },
  {
    registration: 'reg_codex_air',
    product: 'Codex',
    label: 'Codex · MacBook Air',
    install: 'installed',
    live: false,
    attached: false,
    checked: true,
    availability: 'offline',
    capabilities: ['turns', 'history']
  },
  {
    registration: 'reg_codex_cli',
    product: 'Codex',
    label: 'Codex · CLI only',
    install: 'notInstalled',
    live: false,
    attached: false,
    checked: false,
    availability: 'offline',
    capabilities: []
  },
  {
    registration: 'reg_dsh_legacy',
    product: 'DSH Web',
    label: 'DSH · Legacy profile',
    install: 'installed',
    live: false,
    attached: false,
    checked: false,
    availability: 'stale',
    capabilities: []
  },
  {
    registration: 'reg_preview_agent',
    product: 'Preview agent',
    label: 'Preview agent · unsupported build',
    install: 'unsupported',
    live: false,
    attached: false,
    checked: false,
    availability: 'stale',
    capabilities: []
  }
];

function copySources(scenario: Scenario): Source[] {
  if (scenario === 'empty') return [];
  const sources = BASE_SOURCES.map((source) => ({
    ...source,
    capabilities: [...source.capabilities]
  }));
  if (scenario === 'cloud' || scenario === 'cloud-unenrolled') {
    for (const source of sources) {
      if (source.registration === 'reg_codex_studio') source.label = 'Codex · Design workstation';
      if (source.registration === 'reg_codex_air') source.label = 'Codex · Office iMac';
      if (source.registration === 'reg_codex_cli') source.label = 'Codex · Office CLI';
    }
  }
  if (scenario === 'offline' || scenario === 'error') {
    for (const source of sources) {
      source.live = false;
      source.availability = source.availability === 'stale' ? 'stale' : 'offline';
    }
  }
  if (scenario === 'unpaired') {
    for (const source of sources) source.checked = false;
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
      mode: 'cloud',
      cloudEnvironment: 'staging',
      configuredMode: 'cloud',
      enrolled: false,
      restartRequired: false
    };
  }
  if (scenario === 'unpaired') {
    return {
      mode: 'standalone',
      cloudEnvironment: 'local',
      configuredMode: 'standalone',
      enrolled: false,
      restartRequired: false
    };
  }
  if (scenario === 'unconfigured') {
    return {
      mode: 'standalone',
      cloudEnvironment: 'local',
      configuredMode: 'standalone',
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
  const scenario = (params.get('scenario') ?? 'default') as Scenario;
  const requestedPairing = params.get('pairing') as PairingState | null;
  const pairingLink = params.get('pairing') === 'link';
  const delayMs = scenario === 'loading' ? 650 : 0;
  const calls: BridgeCall[] = [];
  let network: 'ok' | 'error' = scenario === 'error' ? 'error' : 'ok';
  let sources = copySources(scenario === 'error' ? 'offline' : scenario);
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
    return sources.map((source) => ({ ...source, capabilities: [...source.capabilities] }));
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
    const mode = configured ? service.mode : null;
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
      version: '0.1.0'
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
    async refreshSources() {
      record('refresh_sources');
      await wait();
      ensureNetwork();
      if (scenario === 'empty') sources = [];
      return cloneSources();
    },
    async setChecked(registration, checked) {
      record('set_checked', { registration, checked });
      ensureNetwork();
      const source = sources.find((item) => item.registration === registration);
      if (source) source.checked = checked;
    },
    async attachSource(registration) {
      record('attach_source', { registration });
      ensureNetwork();
      const source = sources.find((item) => item.registration === registration);
      if (source) {
        if (source.install === 'installedWithoutPlugin') source.install = 'installed';
        source.attached = true;
      }
    },
    async installDshPlugin(profile) {
      record('install_dsh_plugin', { profile });
      await wait();
      ensureNetwork();
      const source = sources.find((item) => item.profile === profile);
      if (source) source.install = 'installed';
      return {
        state: 'installed',
        detail: 'Plugin installed. Restart this DSH profile, then Add or refresh sources.',
        restartRequired: true
      };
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
