import {
  PAIRING_STATES,
  count,
  projectDiagnosticsEndpoint,
  projectEnrollResult,
  projectEnrollUriInfo,
  projectIncarnation,
  projectOwnerSnapshot,
  projectRuntimeSnapshot,
  projectSignInView,
  projectSourceControls,
  safeOrigin,
  safeText,
  timestamp,
  trimRustWhitespace
} from './bridge.project';
import { HUB_STATE_CHANGED, HUB_WINDOW_CLOSED_EVENT, HubBridgeError } from './bridge.types';
import type {
  CloudState,
  HubBridge,
  PairingState,
  PairingStatus,
  ServiceSettings,
  SignInView
} from './bridge.types';
import {
  OPENCODE_RESTART_DETAIL,
  RESTART_DETAIL,
  SCENARIOS,
  STARTUP_FAILURE_DETAIL,
  demoAgents,
  demoStudio,
  initialCloud,
  initialRecentErrors,
  initialServiceSettings,
  stateToRuntime,
  type Scenario
} from './bridge.mock-fixtures';

interface BridgeCall {
  command: string;
  args?: Record<string, unknown>;
  at: number;
}

/** Browser-only controls used by the Playwright acceptance suite. */
interface HubMockControl {
  calls: BridgeCall[];
  /** Choose the outcome of the next three-step enrollment diagnostic. */
  setEnrollOutcome(outcome: EnrollOutcome): void;
  /** Reject the next `enroll_standalone_server` call without a diagnostic result. */
  failNextEnroll(): void;
  setDisplayNameFailure(enabled: boolean): void;
  setDisconnectFailure(enabled: boolean): void;
  setPairingState(state: PairingState, detail?: string | null): void;
  /** Model the device completing PairingFinish: the backend auto-approves the active invitation. */
  finishPairingClaim(): void;
  /** Make the next cancel_standalone_pairing call reject without clearing the live invitation. */
  failNextPairingCancel(): void;
  /** Reject the next pairing_status read without changing the live invitation. */
  failNextPairingStatus(): void;
  setSignInState(state: SignInView['state'], error?: string | null): void;
  setNativeConfirmation(accepted: boolean): void;
  setRemoteDisableUnavailable(): void;
  setCloudState(state: CloudState, message?: string | null): void;
  setNetwork(state: 'ok' | 'error'): void;
  setDshControlOffline(): void;
  setDiscoveryFailure(enabled: boolean): void;
  setRuntimeSnapshotFailure(enabled: boolean): void;
  /** Make one Agent row fail while emitting the resulting state event. */
  setAgentFailure(id: string, detail?: string): void;
  /** Return one Agent row to ready with a fresh incarnation, emitting a state event. */
  restartAgent(
    id: string,
    instance: { instanceId: string; endpoint?: string; startedAtUnixMs?: number }
  ): void;
  setExternalPresence(agent: boolean, device: boolean): void;
  /**
   * Hold the next source reads open while capturing their response at request
   * time, so a test can prove a stale response never overwrites newer data.
   */
  holdNextSourceResponses(count: number, delayMs?: number): void;
  /** Hold the next enrollment URI parse response open at its captured result. */
  holdNextEnrollParse(): void;
  releaseEnrollParse(): void;
  /** Hold the next enrollment response open while the three-step check runs. */
  holdNextEnroll(): void;
  releaseEnroll(): void;
  holdNextPairingStatus(): void;
  releasePairingStatus(): void;
  /**
   * Hold the next owner snapshot read open, then resolve it on release or
   * reject it when `fail` is set (a transient read failure that leaves the
   * network usable for later reads).
   */
  holdNextOwnerSnapshot(fail?: boolean): void;
  releaseOwnerSnapshot(): void;
  /**
   * Hold the next `list_sources` read open at its captured response, so a test
   * can prove a newer refresh does not start a second overlapping discovery
   * chain while one is pending and that the latest result wins after release.
   */
  holdNextListSources(): void;
  releaseListSources(): void;
  /**
   * Hold the next `service_settings` read open until released, then resolve it
   * or reject it when `fail` is set. This gives Advanced/Settings tests an
   * explicit in-flight and settlement signal instead of a real-time sleep.
   */
  holdNextServiceSettings(fail?: boolean): void;
  releaseServiceSettings(): void;
  /** Change the Host name returned by later `service_settings` reads (fixture only). */
  setServiceHostName(name: string): void;
  /**
   * Hold the next window-close response open so the window stays mounted while
   * the close is in flight; release it to dispatch the closed event or reject
   * it when `fail` is set.
   */
  holdNextWindowClose(fail?: boolean): void;
  releaseWindowClose(): void;
  /**
   * The exact CA PEM handed to the most recent `enroll_standalone_server` call,
   * or `null` when none was submitted. Kept out of `calls` so the call log
   * still never records CA contents; fixture-only verification accessor.
   */
  lastEnrollCaPem(): string | null;
  resetCalls(): void;
}

export type EnrollOutcome =
  'ok' | 'tls_fail' | 'ws_fail' | 'expired' | 'used' | 'rate_limited' | 'lan_timeout';

declare global {
  interface Window {
    __whaleReinHubMock?: HubMockControl;
  }
}

type BridgeHoldKind =
  | 'parse-enroll'
  | 'enroll'
  | 'pairing-status'
  | 'owner-snapshot'
  | 'list-sources'
  | 'service-settings'
  | 'window-close';

interface BridgeHold {
  promise: Promise<void>;
  release: () => void;
  fail?: boolean;
}

const MOCK_DIAGNOSTICS_ENDPOINT = '127.0.0.1:39471';
const MOCK_PAIRING_URI =
  'whalerein://pair?v=1&access=https%3A%2F%2Faccess.example.test&host=host-test-1&token=0123456789abcdef0123456789abcdef&exp=4102444800&fp=4F2A9C1D77B03E58';
// A 32-byte Base64URL token without padding is exactly 43 characters, and its
// final character must leave the two trailing bits zero (`URL_SAFE_NO_PAD`
// rejects a non-canonical last symbol).
const ENROLL_TOKEN_PATTERN = /^[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]$/;

/**
 * Mirror `parse_enrollment_uri` in
 * `host/desktop/src/commands/standalone.rs`; the token is validated, never
 * returned. The native parser trims with Rust `str::trim` and then parses the
 * URI with the WHATWG URL grammar, so the mock does the same: the URL parser
 * ignores a fragment, an extra path or userinfo on the non-special `whalerein`
 * scheme, normalizes the scheme but keeps host case (only `enroll` matches),
 * and takes the last value of a duplicated query key.
 */
function parseEnrollUri(raw: string): {
  accessOrigin: string;
  hasToken: boolean;
  isInsecureHttp: boolean;
  isValid: boolean;
} {
  const invalid = {
    accessOrigin: '',
    hasToken: false,
    isInsecureHttp: false,
    isValid: false
  };
  let url: URL;
  try {
    url = new URL(trimRustWhitespace(raw));
  } catch {
    return invalid;
  }
  if (url.protocol !== 'whalerein:' || url.hostname !== 'enroll') return invalid;
  let version: string | null = null;
  let access = '';
  let token = '';
  for (const [key, value] of url.searchParams) {
    if (key === 'v') version = value;
    else if (key === 'access') access = value;
    else if (key === 'token') token = value;
  }
  // Reuse the same origin normalization the native projection applies, so the
  // mock parser refuses the port spellings Rust's `validate_access_origin`
  // refuses instead of silently normalizing them.
  const accessOrigin = safeOrigin(access);
  const hasToken = ENROLL_TOKEN_PATTERN.test(token);
  // `parse_standalone_enroll_uri` returns the empty invalid shape for every
  // failure, never a partial origin or token verdict, so the window cannot
  // treat a rejected code as partially recognized.
  if (version !== '1' || accessOrigin === '' || !hasToken) return invalid;
  return {
    accessOrigin,
    hasToken: true,
    isInsecureHttp: accessOrigin.startsWith('http://'),
    isValid: true
  };
}

function originLabel(origin: string): string {
  try {
    return new URL(origin).host;
  } catch {
    return origin;
  }
}

function enrollStepWire(outcome: EnrollOutcome, origin: string): Array<Record<string, unknown>> {
  const label = originLabel(origin);
  const transportOk = {
    id: 'transport',
    status: 'ok',
    message: `Reached ${label} and trusted its certificate.`
  };
  const tokenOk = {
    id: 'token',
    status: 'ok',
    message: 'The enrollment code was redeemed and this Host is now trusted.'
  };
  const wsOk = {
    id: 'ws',
    status: 'ok',
    message: `The WebSocket relay at ${label} answered the handshake.`
  };
  const skipped = (id: 'token' | 'ws', reason: string) => ({
    id,
    status: 'skipped',
    message: `Not run because ${reason}.`
  });
  switch (outcome) {
    case 'tls_fail':
      return [
        {
          id: 'transport',
          status: 'failed',
          code: 'tls_untrusted',
          message: `The TLS certificate for ${label} is not trusted by this computer.`
        },
        skipped('token', 'the server address could not be checked'),
        skipped('ws', 'the server address could not be checked')
      ];
    case 'lan_timeout':
      return [
        {
          id: 'transport',
          status: 'failed',
          code: 'lan_timeout',
          message: `The connection to ${label} timed out.`
        },
        skipped('token', 'the server address could not be checked'),
        skipped('ws', 'the server address could not be checked')
      ];
    case 'expired':
      return [
        transportOk,
        {
          id: 'token',
          status: 'failed',
          code: 'token_expired',
          message: 'This enrollment code expired before it was redeemed.'
        },
        skipped('ws', 'the enrollment code was rejected')
      ];
    case 'used':
      return [
        transportOk,
        {
          id: 'token',
          status: 'failed',
          code: 'token_used',
          message: 'This enrollment code was already used by another Host.'
        },
        skipped('ws', 'the enrollment code was rejected')
      ];
    case 'rate_limited':
      return [
        transportOk,
        {
          id: 'token',
          status: 'failed',
          code: 'rate_limited',
          message:
            'Too many enrollment attempts from this address; the server is rate limiting requests.'
        },
        skipped('ws', 'the enrollment code was rejected')
      ];
    case 'ws_fail':
      return [
        transportOk,
        tokenOk,
        {
          id: 'ws',
          status: 'failed',
          code: 'ws_upgrade_failed',
          message: `${label} answered HTTP but rejected the WebSocket handshake.`
        }
      ];
    default:
      return [transportOk, tokenOk, wsOk];
  }
}

export function createMockBridge(): HubBridge {
  const params = new URLSearchParams(window.location.search);
  const requested = (params.get('scenario') ?? 'default') as Scenario;
  const scenario = SCENARIOS.has(requested) ? requested : 'default';
  const requestedPairing = params.get('pairing') as PairingState | null;
  const delayMs = scenario === 'loading' ? 650 : 0;
  const calls: BridgeCall[] = [];
  const startedAtUnixMs = Date.now() - 2 * 60 * 60 * 1000 - 5 * 60 * 1000;
  let network: 'ok' | 'error' = scenario === 'network-error' ? 'error' : 'ok';
  let agents = demoAgents(scenario);
  let cloud = initialCloud(scenario);
  let recentErrors = initialRecentErrors(scenario);
  let runtimeFailure = scenario === 'runtime-error';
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
                ? 'Paired with New phone.'
                : requestedPairing === 'error'
                  ? 'Pairing failed while reading /Users/example/.whalerein/hub.sock (token=abc123).'
                  : null
        }
      : null;
  const service = initialServiceSettings(
    scenario,
    params.get('debug') === '1',
    params.get('channel')
  );
  // Production keeps a Standalone enrollment dormant while Cloud is selected,
  // and a Cloud account survives a Standalone detour; the fixture mirrors both
  // so mode switches exercise the same projections as `AppState`.
  let dormantStandalone = service.mode === 'standalone' ? service.standalone : null;
  let dormantAccountEmail = service.mode === 'cloud' ? service.accountEmail : null;
  let signIn = projectSignInView({ state: scenario === 'session-expired' ? 'expired' : 'idle' });
  let nativeConfirmation = true;
  let remoteDisableUnavailable = false;
  let failNextPairingCancel = false;
  let failNextPairingStatus = false;
  const incarnation = {
    currentInstanceId: 'incarnation-1',
    endpoint: 'Local socket',
    startedAtUnixMs
  };
  let enrollOutcome: EnrollOutcome = 'ok';
  let rejectNextEnroll = false;
  let lastEnrollCaPemValue: string | null = null;
  let displayNameFailure = false;
  let disconnectFailure = false;

  function notify() {
    window.dispatchEvent(new Event(HUB_STATE_CHANGED));
  }
  let sourceHoldRemaining = 0;
  let sourceHoldDelayMs = 0;
  let discoveryFailure = scenario === 'discovery-error';
  const holds: Record<
    BridgeHoldKind,
    { pending: BridgeHold | null; release: (() => void) | null }
  > = {
    'parse-enroll': { pending: null, release: null },
    enroll: { pending: null, release: null },
    'pairing-status': { pending: null, release: null },
    'owner-snapshot': { pending: null, release: null },
    'list-sources': { pending: null, release: null },
    'service-settings': { pending: null, release: null },
    'window-close': { pending: null, release: null }
  };

  function holdNext(kind: BridgeHoldKind, fail = false) {
    let release!: () => void;
    const promise = new Promise<void>((resolve) => {
      release = resolve;
    });
    holds[kind] = { pending: { promise, release, fail }, release };
  }

  function releaseHeld(kind: BridgeHoldKind) {
    const held = holds[kind];
    holds[kind] = { pending: null, release: null };
    held.pending?.release();
    held.release?.();
  }

  /**
   * Resolve once the test releases the hold. A hold applies to the request that
   * is already in flight when it is installed, so the captured response can be
   * delivered after a later state event.
   */
  async function waitForHold(kind: BridgeHoldKind): Promise<boolean> {
    const held = holds[kind].pending;
    if (!held) return false;
    holds[kind].pending = null;
    await held.promise;
    return held.fail === true;
  }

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
  // A device that finishes pairing while this window owns the invitation is
  // auto-approved by the backend; the terminal outcome is reported through
  // `pairing_status`, never as an owner-side approval request.
  const pairedDeviceName = 'New phone';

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

  function ensureRuntimeAvailable() {
    if (scenario === 'startup-error') throw new HubBridgeError(STARTUP_FAILURE_DETAIL);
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

  /**
   * Apply the bundled App Server plugin to one discovered row. Both products
   * reply with the same fresh source list and restart requirement.
   */
  function applyAppServer(command: string, id: string, unavailable: string, restartDetail: string) {
    record(command, { id });
    ensureNetwork();
    const agent = agents.find((entry) => entry.id === id && entry.appServer?.repairable);
    if (!agent?.appServer) throw new HubBridgeError(unavailable);
    agent.appServer = {
      ...agent.appServer,
      state: 'restart',
      detail: null,
      repairable: false
    };
    agent.status = 'needsRestart';
    agent.detail = restartDetail;
    return { sources: cloneControls(), restartRequired: true };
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
      ensureRuntimeAvailable();
      if (runtimeFailure) throw new HubBridgeError('Runtime snapshot unavailable.');
      return respondWithSource(() => projectRuntimeSnapshot(snapshotWire()));
    },
    async ownerSnapshot() {
      record('owner_snapshot');
      ensureRuntimeAvailable();
      ensureNetwork();
      if (runtimeFailure) throw new HubBridgeError('Runtime snapshot unavailable.');
      const response = projectOwnerSnapshot({
        runtime: snapshotWire(),
        clients,
        paired_devices: [
          ...ownerClients.map((client) => ({
            ...client,
            connected: clients.some((row) => row.device_id === client.device_id),
            revoked: revoked.has(client.device_id)
          }))
        ],
        // The Rust projection keeps the field for downgrade compatibility, but
        // zero-confirmation pairing never queues an owner-side request.
        pairing_requests: []
      });
      // Capture the owner view when the read starts; releasing after a network
      // failure rejects the refresh like a real failed snapshot read.
      if (await waitForHold('owner-snapshot')) {
        throw new HubBridgeError('WhaleRein Hub could not read the owner snapshot.');
      }
      ensureNetwork();
      return response;
    },
    async ownerAgentIncarnation(agentId) {
      record('owner_agent_incarnation', { agentId });
      return projectIncarnation({
        current_instance_id: incarnation.currentInstanceId,
        endpoint: incarnation.endpoint,
        started_at_unix_ms: incarnation.startedAtUnixMs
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
    async diagnosticsEndpoint() {
      record('diagnostics_endpoint');
      ensureRuntimeAvailable();
      await wait();
      ensureNetwork();
      return projectDiagnosticsEndpoint({
        endpoint: scenario === 'no-diagnostics' ? null : MOCK_DIAGNOSTICS_ENDPOINT
      });
    },
    async serviceSettings() {
      record('service_settings');
      // Capture a hold before the simulated IPC latency so a test that arms the
      // hold and triggers the read in one page turn observes a real in-flight
      // request; releasing with `fail` rejects it explicitly.
      if (await waitForHold('service-settings')) {
        throw new HubBridgeError('The service settings could not be read.');
      }
      await wait();
      ensureNetwork();
      return cloneService();
    },
    async switchServiceMode(mode, cloudEnvironment) {
      record('switch_service_mode', { mode, cloudEnvironment });
      ensureNetwork();
      if (!service.allowEnvironmentSelection && cloudEnvironment !== 'production')
        throw new HubBridgeError('Cloud is locked to Production.');
      if (service.mode === mode && service.cloudEnvironment === cloudEnvironment) return;
      if (cloudEnvironment !== service.cloudEnvironment) {
        service.accountEmail = null;
        dormantAccountEmail = null;
        signIn = projectSignInView({ state: 'idle' });
      }
      // Switching authority clears live channels and device presence.
      if (service.mode !== mode) clients = [];
      service.mode = mode;
      service.cloudEnvironment = cloudEnvironment;
      service.error = undefined;
      if (mode === 'standalone') {
        // Switching to Cloud keeps a self-hosted enrollment dormant instead of
        // deleting the one-time server secret; switching back reuses it.
        if (service.accountEmail) dormantAccountEmail = service.accountEmail;
        service.accountEmail = null;
        service.standalone = dormantStandalone;
        dormantStandalone = null;
        signIn = projectSignInView({ state: 'idle' });
        cloud = initialCloud(
          service.standalone
            ? 'standalone'
            : service.legacyStandaloneRelay
              ? 'standalone-legacy'
              : 'standalone-unset'
        );
      } else {
        dormantStandalone = service.standalone;
        service.standalone = null;
        service.accountEmail = dormantAccountEmail;
        dormantAccountEmail = null;
        signIn = projectSignInView({ state: service.accountEmail ? 'signedIn' : 'idle' });
        cloud = initialCloud(service.accountEmail ? 'cloud' : 'signed-out');
      }
      notify();
    },
    async setStandaloneRelay(address) {
      record('set_standalone_relay', { address });
      // Mirror `commands::set_standalone_relay`: the retired relay form is
      // refused without touching the selection; the enrollment code is the
      // only way to connect a self-hosted server.
      throw new HubBridgeError(
        'Relay addresses are no longer supported. Re-enroll this Hub with a new enrollment code from your self-hosted server.'
      );
    },
    async parseStandaloneEnrollUri(raw) {
      // The raw code carries a one-time token, so the recorded call keeps no
      // arguments. Only the projected `hasToken` flag ever leaves this method.
      record('parse_standalone_enroll_uri');
      await wait();
      const info = projectEnrollUriInfo(parseEnrollUri(raw));
      // Capture the parsed verdict, then model an IPC reply that arrives late.
      await waitForHold('parse-enroll');
      return info;
    },
    async enrollStandaloneServer(input) {
      // Same rule as the parser: never record the enroll URI or CA contents in
      // `calls`. The separate fixture-only `lastEnrollCaPem()` accessor lets a
      // test assert the exact submitted CA payload without leaking it there.
      lastEnrollCaPemValue = input.caPem ?? null;
      record('enroll_standalone_server', {
        displayName: input.displayName,
        hasCa: Boolean(input.caPem?.trim())
      });
      await wait();
      ensureNetwork();
      if (rejectNextEnroll) {
        rejectNextEnroll = false;
        throw new HubBridgeError('The local service did not accept the enrollment request.');
      }
      const parsed = parseEnrollUri(input.enrollUri);
      if (!parsed.isValid) {
        return projectEnrollResult({
          steps: [
            {
              id: 'transport',
              status: 'failed',
              code: 'invalid_request',
              message: 'The enrollment code is not valid.'
            },
            {
              id: 'token',
              status: 'skipped',
              message: 'Not run because the server address could not be checked.'
            },
            {
              id: 'ws',
              status: 'skipped',
              message: 'Not run because the server address could not be checked.'
            }
          ],
          server: null
        });
      }
      const displayName = input.displayName.trim() || 'WhaleRein Hub';
      const steps = enrollStepWire(enrollOutcome, parsed.accessOrigin);
      // Model the three-step network check taking a while: the outcome is
      // already decided, but the window has not received it yet.
      await waitForHold('enroll');
      if (enrollOutcome !== 'ok') return projectEnrollResult({ steps, server: null });
      service.mode = 'standalone';
      service.accountEmail = null;
      service.legacyStandaloneRelay = false;
      service.standaloneRelay = null;
      service.error = undefined;
      service.hostName = displayName;
      service.hostId = 'host-test-1';
      service.standalone = {
        accessOrigin: parsed.accessOrigin,
        displayName,
        hostId: 'host-test-1',
        authorityId: 'standalone:host-test-1',
        caConfigured: Boolean(input.caPem?.trim())
      };
      dormantStandalone = null;
      cloud = initialCloud('standalone');
      notify();
      return projectEnrollResult({ steps, server: service });
    },
    async updateStandaloneDisplayName(name) {
      record('update_standalone_display_name', { name });
      await wait();
      ensureNetwork();
      if (displayNameFailure)
        throw new HubBridgeError('The display name could not be saved. Try again.');
      const trimmed = name.trim();
      if (!trimmed) throw new HubBridgeError('Enter a display name.');
      if (!service.standalone)
        throw new HubBridgeError('No self-hosted server is connected to this Hub.');
      const displayName = trimmed;
      service.standalone = { ...service.standalone, displayName };
      service.hostName = displayName;
      notify();
    },
    async disconnectStandaloneServer() {
      record('disconnect_standalone_server');
      await wait();
      ensureNetwork();
      if (disconnectFailure)
        throw new HubBridgeError('The self-hosted server could not be disconnected. Try again.');
      service.standalone = null;
      dormantStandalone = null;
      service.legacyStandaloneRelay = false;
      service.standaloneRelay = null;
      service.error = undefined;
      cloud = initialCloud('standalone-unset');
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
      // Mirror the production warning dialog owned by `sign_out_notice`
      // (host/desktop/src/commands/account.rs) so the window test pins the
      // copy the owner actually sees, not a mock-only placeholder.
      if (remoteDisableUnavailable)
        record('alert_native', {
          title: 'Cloud Host status',
          message:
            'You signed out on this computer. WhaleRein Cloud could not confirm that the Host was disabled.'
        });
    },
    async confirmNative(title, message) {
      record('confirm_native', { title, message });
      return nativeConfirmation;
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
      ensureRuntimeAvailable();
      if (discoveryFailure) throw new HubBridgeError('Agent discovery failed');
      // Capture the response at request time so a held read can be delivered
      // after a newer state change, proving which result the UI applies.
      const response = cloneControls();
      if (sourceHoldRemaining > 0) {
        sourceHoldRemaining -= 1;
        await new Promise((resolve) => setTimeout(resolve, sourceHoldDelayMs));
        ensureNetwork();
        await waitForHold('list-sources');
        return response;
      }
      await wait();
      ensureNetwork();
      await waitForHold('list-sources');
      return response;
    },
    async applyDshAppServer(id) {
      return applyAppServer(
        'apply_dsh_app_server',
        id,
        'This DSH profile cannot be repaired.',
        RESTART_DETAIL
      );
    },
    async applyOpenCodeAppServer(id) {
      return applyAppServer(
        'apply_opencode_app_server',
        id,
        'This OpenCode workspace cannot be repaired.',
        OPENCODE_RESTART_DETAIL
      );
    },
    async reinstallAppServer(product, id) {
      record('reinstall_app_server', { product, id });
      ensureNetwork();
      const agent = agents.find(
        (entry) =>
          entry.id === id &&
          entry.product.trim().toLowerCase() === product &&
          entry.appServer &&
          entry.appServer.state !== 'missing' &&
          entry.appServer.state !== 'unsupported'
      );
      if (!agent?.appServer) {
        throw new HubBridgeError('This agent plugin cannot be reinstalled right now.');
      }
      const restartDetail = product === 'opencode' ? OPENCODE_RESTART_DETAIL : RESTART_DETAIL;
      agent.appServer = {
        ...agent.appServer,
        state: 'restart',
        detail: null,
        repairable: false
      };
      agent.status = 'needsRestart';
      agent.detail = restartDetail;
      return { sources: cloneControls(), restartRequired: true };
    },
    async uninstallAppServer(product, id) {
      record('uninstall_app_server', { product, id });
      ensureNetwork();
      const agent = agents.find(
        (entry) =>
          entry.id === id &&
          entry.product.trim().toLowerCase() === product &&
          entry.appServer &&
          entry.appServer.state !== 'missing' &&
          entry.appServer.state !== 'unsupported'
      );
      if (!agent?.appServer) {
        throw new HubBridgeError('This agent plugin cannot be uninstalled right now.');
      }
      const affected =
        product === 'opencode'
          ? agents.filter((entry) => entry.product.trim().toLowerCase() === 'opencode')
          : [agent];
      const restartRequired = affected.some((entry) => entry.runtime !== null);
      for (const entry of affected) {
        entry.remoteEnabled = false;
        entry.canToggle = false;
        entry.status = 'needsSetup';
        entry.detail = null;
        if (entry.appServer) {
          entry.appServer = {
            ...entry.appServer,
            state: 'missing',
            installedVersion: null,
            detail: null,
            repairable: true
          };
        }
      }
      return { sources: cloneControls(), restartRequired };
    },
    async setSourceRemoteEnabled(id, enabled) {
      record('set_source_remote_enabled', { id, enabled });
      await new Promise((resolve) => setTimeout(resolve, 140));
      ensureNetwork();
      // Mirror the backend entry guards: sharing changes need a durable
      // authority for the selected mode (an active Cloud session or a bound
      // self-hosted server).
      if (service.mode === 'standalone' && service.standalone === null) {
        throw new HubBridgeError(
          enabled
            ? 'Connect a self-hosted server before enabling remote control.'
            : 'Connect a self-hosted server before changing remote control.'
        );
      }
      if (service.mode === 'cloud' && service.accountEmail === null) {
        throw new HubBridgeError(
          enabled
            ? 'Sign in to WhaleRein Cloud before enabling remote control.'
            : 'Sign in to WhaleRein Cloud before changing remote control.'
        );
      }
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
      if (scenario === 'standalone-unset') {
        throw new HubBridgeError(
          'This Hub is not connected to a self-hosted server. Connect one from Settings, then try again.'
        );
      }
      if (scenario === 'standalone-error') {
        throw new HubBridgeError(
          'The self-hosted server configuration could not be read. Re-enroll the server in Advanced, then try again.'
        );
      }
      if (scenario === 'standalone-legacy') {
        throw new HubBridgeError(
          'This Hub was configured with an old relay address. Re-enroll it with a new enrollment code, then try again.'
        );
      }
      activePairing = true;
      pairingState = pendingPairing?.state ?? 'waiting';
      pairingDetail = pendingPairing?.detail ?? null;
      pendingPairing = null;
      return {
        invitation: MOCK_PAIRING_URI,
        fingerprint: '4F2A9C1D77B03E58',
        expiresAtUnixMs:
          pairingState === 'expired' ? Date.now() - 1000 : Date.now() + 10 * 60 * 1000
      };
    },
    async cancelStandalonePairing() {
      record('cancel_standalone_pairing');
      if (failNextPairingCancel) {
        failNextPairingCancel = false;
        throw new HubBridgeError('The invitation could not be cancelled. Try again.');
      }
      ensureNetwork();
      activePairing = false;
      pairingState = 'idle';
      pairingDetail = null;
    },
    async pairingStatus() {
      record('pairing_status');
      ensureNetwork();
      if (failNextPairingStatus) {
        failNextPairingStatus = false;
        throw new HubBridgeError('The local pairing service did not answer.');
      }
      const response: PairingStatus = !activePairing
        ? { state: 'idle', detail: null }
        : { state: pairingState, detail: safeText(pairingDetail, 200) || null };
      // Capture the backend status when the read starts, so a held response
      // models a slow read that started before a later event changed the state.
      await waitForHold('pairing-status');
      return response;
    },
    async openPairingWindow() {
      record('open_pairing_window');
      window.location.hash = '#/pairing';
    },
    async closeWindow(label) {
      const target = label ?? 'settings';
      record('close_window', { label: target });
      // A native close is a round trip; holding it models a close that is still
      // in flight while the webview stays alive.
      if (await waitForHold('window-close')) {
        throw new HubBridgeError('The window could not close.');
      }
      window.dispatchEvent(new CustomEvent(HUB_WINDOW_CLOSED_EVENT));
    }
  };

  const control: HubMockControl = {
    calls,
    setEnrollOutcome(outcome) {
      enrollOutcome = outcome;
    },
    failNextEnroll() {
      rejectNextEnroll = true;
    },
    setDisplayNameFailure(enabled) {
      displayNameFailure = enabled;
    },
    setDisconnectFailure(enabled) {
      disconnectFailure = enabled;
    },
    finishPairingClaim() {
      // A matching FINISH auto-approves the invitation the open window owns;
      // `pairing_status` then reports the terminal paired outcome.
      activePairing = true;
      pairingState = 'paired';
      pairingDetail = `Paired with ${pairedDeviceName}.`;
      notify();
    },
    failNextPairingCancel() {
      failNextPairingCancel = true;
    },
    failNextPairingStatus() {
      failNextPairingStatus = true;
    },
    setPairingState(state, detail = null) {
      activePairing = true;
      pairingState = state;
      pairingDetail = detail;
      notify();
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
    setRuntimeSnapshotFailure(enabled) {
      runtimeFailure = enabled;
    },
    setAgentFailure(id, detail = 'The agent stopped responding.') {
      const agent = agents.find((entry) => entry.id === id);
      if (!agent) return;
      agent.status = 'error';
      agent.runtime = 'failed';
      agent.remoteEnabled = false;
      agent.detail = detail;
      notify();
    },
    restartAgent(id, instance) {
      const agent = agents.find((entry) => entry.id === id);
      if (!agent) return;
      agent.status = 'ready';
      agent.runtime = 'attached';
      agent.remoteEnabled = true;
      agent.canToggle = true;
      agent.detail = null;
      incarnation.currentInstanceId = instance.instanceId;
      incarnation.endpoint = instance.endpoint ?? 'Local socket';
      incarnation.startedAtUnixMs = instance.startedAtUnixMs ?? Date.now();
      notify();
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
    holdNextEnrollParse() {
      holdNext('parse-enroll');
    },
    releaseEnrollParse() {
      releaseHeld('parse-enroll');
    },
    holdNextEnroll() {
      holdNext('enroll');
    },
    releaseEnroll() {
      releaseHeld('enroll');
    },
    holdNextPairingStatus() {
      holdNext('pairing-status');
    },
    releasePairingStatus() {
      releaseHeld('pairing-status');
    },
    holdNextOwnerSnapshot(fail = false) {
      holdNext('owner-snapshot', fail);
    },
    releaseOwnerSnapshot() {
      releaseHeld('owner-snapshot');
    },
    holdNextListSources() {
      holdNext('list-sources');
    },
    releaseListSources() {
      releaseHeld('list-sources');
    },
    holdNextServiceSettings(fail = false) {
      holdNext('service-settings', fail);
    },
    releaseServiceSettings() {
      releaseHeld('service-settings');
    },
    setServiceHostName(name) {
      service.hostName = name;
    },
    holdNextWindowClose(fail = false) {
      holdNext('window-close', fail);
    },
    releaseWindowClose() {
      releaseHeld('window-close');
    },
    lastEnrollCaPem() {
      return lastEnrollCaPemValue;
    },
    resetCalls() {
      calls.length = 0;
      lastEnrollCaPemValue = null;
    }
  };

  window.__whaleReinHubMock = control;
  return bridge;
}
