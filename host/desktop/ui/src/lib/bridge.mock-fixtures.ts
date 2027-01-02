import { projectServiceSettings } from './bridge.project';
import type {
  BuildChannel,
  CloudState,
  AppServerHealth,
  ErrorLayer,
  RecentError,
  ServiceSettings,
  SnapshotSourceState,
  SourceControlStatus
} from './bridge.types';

// Use these fixtures to seed each scenario. The mock bridge owns all later mutations.
export type Scenario =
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
  | 'standalone-unset-error'
  | 'standalone'
  | 'standalone-error'
  | 'standalone-legacy'
  | 'startup-error'
  | 'discovery-error'
  | 'runtime-error'
  | 'empty'
  | 'loading'
  | 'network-error'
  | 'discovered'
  | 'identity-unstable'
  | 'codex-local'
  | 'dsh-ready'
  | 'dsh-app-server-conflict'
  | 'opencode-installable'
  | 'opencode-update'
  | 'opencode-restart'
  | 'opencode-ready'
  | 'opencode-unsupported'
  | 'opencode-not-installed'
  | 'opencode-mixed'
  | 'acp-ready'
  | 'acp-off'
  | 'acp-custom';

export const SCENARIOS = new Set<Scenario>([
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
  'standalone-unset-error',
  'standalone',
  'standalone-error',
  'standalone-legacy',
  'startup-error',
  'discovery-error',
  'runtime-error',
  'empty',
  'loading',
  'network-error',
  'discovered',
  'identity-unstable',
  'codex-local',
  'dsh-ready',
  'dsh-app-server-conflict',
  'opencode-installable',
  'opencode-update',
  'opencode-restart',
  'opencode-ready',
  'opencode-unsupported',
  'opencode-not-installed',
  'opencode-mixed',
  'acp-ready',
  'acp-off',
  'acp-custom'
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
  lastError?: RecentError | null;
  appServer?: AppServerHealth;
  /** Snapshot-only rows exercise the merge without a matching control. */
  snapshotOnly?: boolean;
  /**
   * Identity a discovered registration moves to after its first successful
   * enable, mirroring the Host replacing a registration key with the public id.
   */
  publicId?: string;
}

export const RESTART_DETAIL =
  'Quit and reopen this DSH profile to finish setup. Restarting WhaleRein Hub is not enough.';
export const OPENCODE_RESTART_DETAIL =
  'Quit and reopen OpenCode to finish setup. Restarting WhaleRein Hub is not enough.';
const OPENCODE_SETUP_DETAIL = 'Set up the WhaleRein plugin for OpenCode, then reopen OpenCode.';
const OPENCODE_UPDATE_DETAIL = 'Update the WhaleRein plugin for OpenCode, then reopen OpenCode.';
const OPENCODE_NOT_INSTALLED_DETAIL = 'OpenCode is not installed on this device.';
const UNSUPPORTED_DETAIL = 'This agent type is not supported yet.';
export const STARTUP_FAILURE_DETAIL =
  'the Hub service could not start: the state directory is unavailable.';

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

export function stateToRuntime(state: MockAgentState): MockAgent {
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

export function demoStudio(): MockAgent {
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

/**
 * OpenCode product fixtures. They stay out of `baseAgents()` on purpose: the
 * mixed-product golden is its own scenario, so every existing settings golden
 * keeps its DSH + Codex rows unchanged.
 */
const OPENCODE_LIVE_LABEL = 'OpenCode · whalerein';

function opencodeReady(): MockAgent {
  return {
    id: 'opencode_whalerein',
    product: 'OpenCode',
    label: OPENCODE_LIVE_LABEL,
    status: 'ready',
    runtime: 'attached',
    remoteEnabled: true,
    canToggle: true,
    detail: null,
    appServer: {
      state: 'ready',
      bundledVersion: '0.1.0',
      installedVersion: '0.1.0',
      runningVersion: '0.1.0',
      detail: null,
      repairable: false
    }
  };
}

function opencodeInstallable(): MockAgent {
  // Before the first OpenCode window there is no workspace profile, so the
  // setup candidate has no durable agent key and is labelled with the product.
  return {
    id: 'opencode_setup',
    product: 'OpenCode',
    label: 'OpenCode',
    status: 'needsSetup',
    runtime: null,
    remoteEnabled: false,
    canToggle: true,
    detail: OPENCODE_SETUP_DETAIL,
    appServer: {
      state: 'missing',
      bundledVersion: '0.1.0',
      installedVersion: null,
      runningVersion: null,
      detail: null,
      repairable: true
    }
  };
}

function opencodeUpdate(profile = 'whalerein'): MockAgent {
  return {
    id: `opencode_${profile}`,
    product: 'OpenCode',
    label: `OpenCode · ${profile}`,
    status: 'needsSetup',
    runtime: null,
    remoteEnabled: false,
    canToggle: true,
    detail: OPENCODE_UPDATE_DETAIL,
    appServer: {
      state: 'update',
      bundledVersion: '0.1.0',
      installedVersion: '0.0.9',
      runningVersion: null,
      detail: null,
      repairable: true
    }
  };
}

function opencodeRestart(): MockAgent {
  return {
    id: 'opencode_whalerein',
    product: 'OpenCode',
    label: OPENCODE_LIVE_LABEL,
    status: 'needsRestart',
    runtime: null,
    remoteEnabled: false,
    canToggle: false,
    detail: OPENCODE_RESTART_DETAIL,
    appServer: {
      state: 'restart',
      bundledVersion: '0.1.0',
      installedVersion: '0.1.0',
      runningVersion: null,
      detail: null,
      repairable: false
    }
  };
}

/**
 * The App Server cannot run for this product on this device. A backend detail
 * (missing binary) outranks the product-named fallback the window renders for
 * an otherwise unexplained unsupported state.
 */
function opencodeUnsupported(detail: string | null): MockAgent {
  return {
    id: 'opencode_setup',
    product: 'OpenCode',
    label: 'OpenCode',
    status: 'unsupported',
    runtime: null,
    remoteEnabled: false,
    canToggle: false,
    detail: null,
    appServer: {
      state: 'unsupported',
      bundledVersion: '0.1.0',
      installedVersion: null,
      runningVersion: null,
      detail,
      repairable: false
    }
  };
}

/**
 * ACP product fixtures. The `acp` product key is shared by the first-class
 * Antigravity agent and every custom `acp-agents.json` agent, so these rows
 * pin the per-row mark: only the Antigravity row wears the Antigravity mark.
 */
function acpAntigravity(enabled: boolean): MockAgent {
  return {
    id: 'acp_antigravity',
    product: 'ACP',
    label: 'Antigravity',
    status: enabled ? 'ready' : 'off',
    runtime: 'attached',
    remoteEnabled: enabled,
    canToggle: true,
    detail: null
  };
}

function acpCustom(): MockAgent {
  return {
    id: 'acp_gemini',
    product: 'ACP',
    label: 'Gemini CLI',
    status: 'ready',
    runtime: 'attached',
    remoteEnabled: true,
    canToggle: true,
    detail: null
  };
}

function dshLive(): MockAgent {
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

export function demoAgents(scenario: Scenario): MockAgent[] {
  if (scenario === 'startup-error') return [];
  if (scenario === 'dsh-ready') {
    return [
      {
        ...stateToRuntime('ready'),
        label: 'DSH · web',
        appServer: {
          state: 'ready',
          installedVersion: '0.1.0',
          bundledVersion: '0.1.0',
          runningVersion: '0.1.0',
          detail: null,
          repairable: false
        }
      },
      demoStudio()
    ];
  }
  if (scenario === 'dsh-app-server-conflict') {
    return [
      {
        ...stateToRuntime('needsSetup'),
        id: 'dsh-plugin-conflict',
        label: 'DSH · Work',
        canToggle: false,
        detail: null,
        appServer: {
          state: 'conflict',
          bundledVersion: '1.0.0',
          installedVersion: '1.0.0',
          runningVersion: null,
          detail: 'Both DSH plugins are installed. Repair this profile and restart DSH.',
          repairable: true
        }
      },
      {
        ...stateToRuntime('needsSetup'),
        id: 'dsh-process-conflict',
        label: 'DSH · Studio',
        canToggle: false,
        detail: null,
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
        detail: null,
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
  if (scenario === 'codex-local') {
    return [
      {
        id: 'codex-local',
        product: 'codex',
        label: 'Codex · Local',
        status: 'off',
        runtime: null,
        remoteEnabled: false,
        canToggle: true,
        detail: null
      }
    ];
  }
  if (scenario === 'opencode-ready') return [opencodeReady()];
  if (scenario === 'opencode-installable') return [opencodeInstallable()];
  if (scenario === 'opencode-update') return [opencodeUpdate()];
  if (scenario === 'opencode-restart') return [opencodeRestart()];
  if (scenario === 'opencode-unsupported') return [opencodeUnsupported(null)];
  if (scenario === 'opencode-not-installed') {
    return [opencodeUnsupported(OPENCODE_NOT_INSTALLED_DETAIL)];
  }
  if (scenario === 'opencode-mixed') {
    // Two OpenCode workspaces plus DSH and Codex rows: the second workspace has
    // an older plugin, so the mixed screen shows setup, update and ready at once.
    return [
      demoStudio(),
      dshLive(),
      opencodeReady(),
      opencodeInstallable(),
      opencodeUpdate('sandbox')
    ];
  }
  if (scenario === 'acp-ready') return [acpAntigravity(true)];
  if (scenario === 'acp-off') return [acpAntigravity(false)];
  if (scenario === 'acp-custom') return [acpCustom()];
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

export function initialServiceSettings(
  scenario: Scenario,
  debug: boolean,
  channel?: string | null
): ServiceSettings {
  const buildChannel: BuildChannel =
    channel === 'preview' ? 'preview' : debug || channel === 'dev' ? 'dev' : 'prod';
  const allowEnvironmentSelection = buildChannel !== 'prod';
  const standalone =
    scenario === 'standalone' ||
    scenario === 'standalone-unset' ||
    scenario === 'standalone-unset-error' ||
    scenario === 'standalone-error' ||
    scenario === 'standalone-legacy';
  // A lost service.json on an enrolled Standalone Hub leaves the selection
  // unbound and reports the loss: the window must explain it instead of
  // looking like a fresh, deliberately un-enrolled Hub.
  const lostSelection = scenario === 'standalone-unset-error';
  // Only the explicit sign-in/expiry/error scenarios are signed out; agent
  // and diagnostic scenarios represent an owner with an active Cloud session.
  const signedOut = [
    'signed-out',
    'session-expired',
    'sign-in-error',
    'errors',
    'network-error',
    'startup-error'
  ].includes(scenario);
  const signedIn = !standalone && !signedOut;
  return projectServiceSettings({
    mode: standalone ? 'standalone' : 'cloud',
    buildChannel,
    cloudEnvironment: allowEnvironmentSelection ? 'staging' : 'production',
    allowEnvironmentSelection,
    accountEmail: signedIn ? 'operator@example.test' : null,
    standaloneRelay:
      scenario === 'standalone' ||
      scenario === 'standalone-error' ||
      scenario === 'standalone-legacy'
        ? 'relay.example.test:8443'
        : null,
    // The deprecated host:port relay is still in service.json, but the new
    // self-hosted profile was never enrolled.
    legacyStandaloneRelay: scenario === 'standalone-legacy',
    standalone:
      scenario === 'standalone' || scenario === 'standalone-error'
        ? {
            accessOrigin: 'https://access.example.test',
            displayName: 'Studio Mac',
            hostId: 'host-test-1',
            authorityId: 'standalone:host-test-1',
            caConfigured: scenario === 'standalone-error'
          }
        : null,
    hostName: lostSelection ? null : 'Studio Mac',
    hostId: lostSelection ? null : 'host-test-1',
    fingerprint: lostSelection ? null : 'A4F29C0188E37B1D',
    error: lostSelection
      ? 'service settings are missing although this Hub has existing state.'
      : scenario === 'standalone-error'
        ? 'The self-hosted server configuration could not be read.'
        : scenario === 'startup-error'
          ? STARTUP_FAILURE_DETAIL
          : undefined
  });
}

interface MockCloud {
  state: CloudState;
  authority: string | null;
  lastError: RecentError | null;
  reconnects: number;
}

export function initialCloud(scenario: Scenario): MockCloud {
  if (scenario === 'cloud' || scenario === 'discovery-error' || scenario === 'runtime-error') {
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
        'The relay transport could not start; check the relay settings and credentials.',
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
  if (
    scenario === 'standalone-unset' ||
    scenario === 'standalone' ||
    scenario === 'standalone-error' ||
    scenario === 'standalone-legacy'
  ) {
    // Standalone mode reports CloudState::Disabled even with a configured or
    // active standalone relay.
    return {
      state: 'disabled',
      authority: scenario === 'standalone-unset' ? null : 'Studio Mac',
      lastError: null,
      reconnects: 0
    };
  }
  return {
    state: 'disabled',
    authority: 'Studio Mac',
    lastError: null,
    reconnects: 0
  };
}

export function initialRecentErrors(scenario: Scenario): RecentError[] {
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
      'The relay transport stopped; check the relay settings and credentials.',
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
