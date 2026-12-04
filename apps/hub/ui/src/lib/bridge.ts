import { createTauriBridge, HubBridgeError } from './bridge.native';
import type { HubBridge } from './bridge.native';

export {
  HUB_WINDOW_CLOSED_EVENT,
  HubBridgeError,
  projectDiagnosticsEndpoint,
  projectRuntimeSnapshot,
  redact,
  safeDetail,
  safeText
} from './bridge.native';
export type {
  ServiceMode,
  CloudEnvironment,
  PairingState,
  CloudState,
  SnapshotSourceState,
  SourceControlStatus,
  ChannelState,
  WatchState,
  ErrorLayer,
  RecentError,
  SnapshotCloud,
  SnapshotSource,
  SnapshotChannel,
  SnapshotWatch,
  BuildInfo,
  RuntimeSnapshot,
  DiagnosticsEndpoint,
  ServiceSettings,
  SignInView,
  AppServerState,
  DshAppServerHealth,
  DshAppServerSetup,
  SourceControl,
  OwnerClient,
  OwnerPairedDevice,
  OwnerPairingRequest,
  OwnerSnapshot,
  AgentIncarnation,
  PairingInfo,
  PairingStatus,
  CodexClient,
  CodexConnection,
  HubBridge
} from './bridge.native';

declare global {
  interface Window {
    __TAURI_INTERNALS__?: unknown;
  }
}

async function connectBridge(): Promise<HubBridge> {
  if (typeof window !== 'undefined' && window.__TAURI_INTERNALS__) {
    return createTauriBridge();
  }
  if (
    (import.meta.env.DEV || import.meta.env.MODE === 'hub-fixtures') &&
    typeof window !== 'undefined'
  ) {
    const { createMockBridge } = await import('./bridge.mock');
    return createMockBridge();
  }
  throw new HubBridgeError('WhaleRein Hub requires the Tauri runtime.');
}

export const bridge = await connectBridge();
