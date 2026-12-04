import type {
  CloudState,
  DshAppServerHealth,
  ErrorLayer,
  HubBridge,
  PairingState,
  RecentError,
  ServiceSettings,
  SignInView,
  SnapshotSourceState,
  SourceControlStatus
} from './bridge.native';
import {
  HUB_STATE_CHANGED,
  HUB_WINDOW_CLOSED_EVENT,
  HubBridgeError,
  PAIRING_STATES,
  RELAY_ADDRESS,
  count,
  projectDiagnosticsEndpoint,
  projectIncarnation,
  projectOwnerSnapshot,
  projectRuntimeSnapshot,
  projectServiceSettings,
  projectSignInView,
  projectSourceControls,
  safeText,
  timestamp
} from './bridge.native';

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
  setSignInState(state: SignInView['state'], error?: string | null): void;
  setNativeConfirmation(accepted: boolean): void;
  setRemoteDisableUnavailable(): void;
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
    __whaleReinHubMock?: HubMockControl;
  }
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
  | 'signed-out'
  | 'session-expired'
  | 'sign-in-error'
  | 'standalone-unset'
  | 'standalone'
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
  'signed-out',
  'session-expired',
  'sign-in-error',
  'standalone-unset',
  'standalone',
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

function stateToRuntime(state: MockAgentState): MockAgent {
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
        detail: null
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
        detail: null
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
        detail: 'Start this agent first.'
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
        detail: 'Turn this on to install the WhaleRein plugin.'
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
        detail: RESTART_DETAIL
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
        detail: UNSUPPORTED_DETAIL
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
        lastError: mockError(
          'adapter_attach_failed',
          'adapter',
          'The runtime snapshot still reports an old connection.'
        )
      };
  }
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
    detail: null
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
      detail: null
    },
    {
      id: 'dsh_3080',
      product: 'DSH',
      label: 'DSH · web · :3080',
      status: 'off',
      runtime: null,
      remoteEnabled: false,
      canToggle: true,
      detail: null
    },
    {
      id: 'codex_workshop',
      product: 'Codex',
      label: 'Codex · Workshop iMac',
      status: 'needsRestart',
      runtime: null,
      remoteEnabled: false,
      canToggle: false,
      detail: RESTART_DETAIL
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
      detail: null
    },
    {
      id: 'dsh_legacy',
      product: 'DSH',
      label: 'DSH · Legacy profile',
      status: 'notRunning',
      runtime: 'offline',
      remoteEnabled: true,
      canToggle: true,
      detail: null
    },
    {
      id: 'preview_agent',
      product: 'Preview agent',
      label: 'Preview agent · unsupported build',
      status: 'unsupported',
      runtime: null,
      remoteEnabled: false,
      canToggle: false,
      detail: UNSUPPORTED_DETAIL
    }
  ];
}

function demoAgents(scenario: Scenario): MockAgent[] {
  if (scenario === 'dsh-app-server-conflict') {
    return [
      {
        ...stateToRuntime('needsSetup'),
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
        ...stateToRuntime('needsSetup'),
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
        ...stateToRuntime('needsSetup'),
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
        detail: null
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
        detail: 'Open the Agent with a durable profile before enabling remote control.'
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
      detail: null
    };
    return [discovered];
  }
  if (scenario === 'needsSetupRestart') {
    return [demoStudio(), stateToRuntime('needsSetup')];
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
        detail: null
      },
      {
        id: 'codex_shared_b',
        product: 'Codex',
        label: 'Codex · Shared workstation',
        status: 'notRunning',
        runtime: 'offline',
        remoteEnabled: false,
        canToggle: false,
        detail: null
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
        snapshotOnly: true
      }
    ];
    return rows;
  }
  if (scenario === 'inactive') {
    return [
      stateToRuntime('notRunning'),
      {
        ...stateToRuntime('notRunning'),
        id: 'dsh_offline',
        product: 'DSH',
        label: 'DSH · Offline profile',
        remoteEnabled: true,
        canToggle: true
      }
    ];
  }
  if (STATUS_SCENARIOS.has(scenario)) {
    const status = scenario as MockAgentState;
    return [demoStudio(), stateToRuntime(status)];
  }
  const agents = baseAgents();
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
    scenario === 'signed-out' ||
    scenario === 'session-expired' ||
    scenario === 'sign-in-error'
  ) {
    for (const agent of agents) {
      if (agent.id === 'codex_studio') agent.label = 'Codex · Design workstation';
      if (agent.id === 'codex_workshop') agent.label = 'Codex · Office iMac';
      if (agent.id === 'codex_cli') agent.label = 'Codex · Office CLI';
    }
  }
  return agents;
}

function initialServiceSettings(scenario: Scenario, debug: boolean): ServiceSettings {
  const signedIn = ['cloud', 'cloud-disabled', 'degraded', 'connecting'].includes(scenario);
  const standalone = scenario === 'standalone' || scenario === 'standalone-unset';
  return projectServiceSettings({
    mode: standalone ? 'standalone' : 'cloud',
    cloudEnvironment: debug ? 'staging' : 'production',
    allowEnvironmentSelection: debug,
    accountEmail: signedIn ? 'operator@example.test' : null,
    standaloneRelay: scenario === 'standalone' ? 'relay.example.test:1883' : null,
    hostName: 'Studio Mac',
    hostId: 'host-test-1',
    fingerprint: 'A4F29C0188E37B1D'
  });
}

interface MockCloud {
  state: CloudState;
  authority: string | null;
  lastError: RecentError | null;
  reconnects: number;
}

function initialCloud(scenario: Scenario): MockCloud {
  if (scenario === 'cloud' || scenario === 'standalone') {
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
      lastError: mockError('runtime_stopped', 'runtime', 'The local service stopped.'),
      reconnects: 0
    };
  }
  if (scenario === 'standalone-unset') {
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

const MOCK_DIAGNOSTICS_ENDPOINT = '127.0.0.1:39471';

export function createMockBridge(): HubBridge & { control: HubMockControl } {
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
  const service = initialServiceSettings(scenario, params.get('debug') === '1');
  let signIn = projectSignInView({ state: scenario === 'session-expired' ? 'expired' : 'idle' });
  let nativeConfirmation = true;
  let remoteDisableUnavailable = false;

  function notify() {
    window.dispatchEvent(new Event(HUB_STATE_CHANGED));
  }
  let sourceHoldRemaining = 0;
  let sourceHoldDelayMs = 0;
  let discoveryFailure = false;

  const ownerFixtures = params.get('owner') === 'devices';
  if (ownerFixtures) {
    agents = [{ ...stateToRuntime('ready'), label: 'DSH · web' }, demoStudio()];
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
    async switchServiceMode(mode, cloudEnvironment) {
      record('switch_service_mode', { mode, cloudEnvironment });
      ensureNetwork();
      if (!service.allowEnvironmentSelection && cloudEnvironment !== 'production')
        throw new HubBridgeError('Cloud is locked to Production.');
      if (cloudEnvironment !== service.cloudEnvironment) {
        service.accountEmail = null;
        signIn = projectSignInView({ state: 'idle' });
      }
      service.mode = mode;
      service.cloudEnvironment = cloudEnvironment;
      cloud = initialCloud(
        mode === 'standalone' && service.standaloneRelay
          ? 'standalone'
          : mode === 'cloud' && service.accountEmail
            ? 'cloud'
            : 'signed-out'
      );
      notify();
    },
    async setStandaloneRelay(address) {
      record('set_standalone_relay', { address });
      ensureNetwork();
      if (address && !RELAY_ADDRESS.test(address))
        throw new HubBridgeError('Enter a valid relay address.');
      service.standaloneRelay = address || null;
      cloud = initialCloud(address ? 'standalone' : 'standalone-unset');
      notify();
    },
    async beginCloudSignIn() {
      record('begin_cloud_sign_in');
      ensureNetwork();
      signIn =
        scenario === 'sign-in-error'
          ? projectSignInView({ state: 'error', error: 'Sign-in timed out. Try again.' })
          : projectSignInView({
              state: 'waiting',
              url: 'https://identity.example.test/activate'
            });
      if (signIn.url) record('open_browser', { url: signIn.url });
      notify();
    },
    async cancelCloudSignIn() {
      record('cancel_cloud_sign_in');
      signIn = projectSignInView({ state: 'idle', error: 'Sign-in cancelled.' });
      notify();
    },
    async signInStatus() {
      record('sign_in_status');
      return { ...signIn };
    },
    async signOutCloud() {
      record('sign_out_cloud');
      service.accountEmail = null;
      cloud = initialCloud('signed-out');
      signIn = projectSignInView({ state: 'idle' });
      notify();
      if (remoteDisableUnavailable) record('alert_native', { title: 'Host disable unavailable' });
    },
    async confirmNative(title, message) {
      record('confirm_native', { title, message });
      return nativeConfirmation;
    },
    async onConnectCodex() {
      return () => {};
    },
    async onStateChanged(refresh) {
      window.addEventListener(HUB_STATE_CHANGED, refresh);
      return () => window.removeEventListener(HUB_STATE_CHANGED, refresh);
    },
    async openAdvancedWindow() {
      record('open_advanced_window');
      window.location.hash = '#/advanced';
    },
    async exportDiagnostics() {
      record('export_diagnostics');
      return true;
    },
    async openLogsFolder() {
      record('open_logs_folder');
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
    async openPairingWindow() {
      record('open_pairing_window');
      window.location.hash = '#/pairing';
    },
    async closeWindow(label) {
      const target = label ?? 'settings';
      record('close_window', { label: target });
      window.dispatchEvent(new CustomEvent(HUB_WINDOW_CLOSED_EVENT));
    }
  };

  const control: HubMockControl = {
    calls,
    finishPairingClaim() {
      ownerClaims = [claimFixture];
      notify();
    },
    setPairingState(state, detail = null) {
      activePairing = true;
      pairingState = state;
      pairingDetail = detail;
    },
    setSignInState(state, error = null) {
      signIn = projectSignInView({ state, error });
      service.accountEmail = state === 'signedIn' ? 'operator@example.test' : null;
      cloud = initialCloud(state === 'signedIn' ? 'cloud' : 'signed-out');
      notify();
    },
    setNativeConfirmation(accepted) {
      nativeConfirmation = accepted;
    },
    setRemoteDisableUnavailable() {
      remoteDisableUnavailable = true;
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
          ...stateToRuntime('ready'),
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
