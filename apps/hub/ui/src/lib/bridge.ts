import { createTauriBridge } from './bridge.native';
import { HubBridgeError, type HubBridge } from './bridge.types';

export { HUB_WINDOW_CLOSED_EVENT } from './bridge.types';
export { safeDetail, safeText } from './bridge.project';
export type {
  CloudEnvironment,
  PairingState,
  SnapshotSource,
  RuntimeSnapshot,
  DiagnosticsEndpoint,
  ServiceSettings,
  SignInView,
  SourceControl,
  OwnerPairingRequest,
  OwnerSnapshot,
  AgentIncarnation,
  PairingInfo,
  PairingStatus,
  CodexClient,
  CodexConnection
} from './bridge.types';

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
