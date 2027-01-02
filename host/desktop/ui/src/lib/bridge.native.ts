import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

import type { AppServerSetup, HubBridge } from './bridge.types';
import {
  projectDiagnosticsEndpoint,
  projectEnrollResult,
  projectEnrollUriInfo,
  projectIncarnation,
  projectOwnerSnapshot,
  projectPairingInfo,
  projectPairingStatus,
  projectRuntimeSnapshot,
  projectServiceSettings,
  projectSignInView,
  projectSourceControls
} from './bridge.project';
import { HUB_STATE_CHANGED } from './bridge.types';

/** Both bundled App Server products reply with the same setup shape. */
async function applyAppServer(
  command: string,
  payload: Record<string, unknown>
): Promise<AppServerSetup> {
  const result = await invoke<Record<string, unknown>>(command, payload);
  return {
    sources: projectSourceControls(result.sources),
    restartRequired: result.restartRequired === true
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
    async parseStandaloneEnrollUri(raw) {
      return projectEnrollUriInfo(await invoke<unknown>('parse_standalone_enroll_uri', { raw }));
    },
    async enrollStandaloneServer(input) {
      return projectEnrollResult(
        await invoke<unknown>('enroll_standalone_server', {
          enrollUri: input.enrollUri,
          displayName: input.displayName,
          caPem: input.caPem
        })
      );
    },
    async updateStandaloneDisplayName(name) {
      await invoke('update_standalone_display_name', { name });
    },
    async disconnectStandaloneServer() {
      await invoke('disconnect_standalone_server');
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
      return applyAppServer('apply_dsh_app_server', { id });
    },
    async applyOpenCodeAppServer(id) {
      return applyAppServer('apply_opencode_app_server', { id });
    },
    async reinstallAppServer(product, id) {
      return applyAppServer('reinstall_app_server', { product, id });
    },
    async uninstallAppServer(product, id) {
      return applyAppServer('uninstall_app_server', { product, id });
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
