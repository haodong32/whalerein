<script lang="ts">
  import { Button } from '@whalerein/ui';
  import { bridge, safeDetail, type OwnerSnapshot } from '../lib/bridge';

  let {
    owner,
    allowRevoke,
    loadError = '',
    onChange
  }: {
    owner: OwnerSnapshot;
    allowRevoke: boolean;
    /**
     * Current Agent/source read failure from Settings. Non-empty means the
     * local service is in an observed outage; a later empty value is recovery.
     */
    loadError?: string;
    onChange: () => Promise<void>;
  } = $props();
  let busy = $state(false);
  let error = $state('');

  // Clear a previous action error only when the observed device/pairing state
  // actually changes, not on every 2-second poll that returns an identical
  // snapshot with a new object reference.
  const ownerSignature = $derived(
    JSON.stringify({
      clients: owner.clients.map((client) => [client.deviceId, client.watches]),
      paired: owner.pairedDevices.map((device) => [device.deviceId, device.revoked])
    })
  );
  let lastOwnerSignature: string | undefined;
  $effect(() => {
    const current = ownerSignature;
    if (lastOwnerSignature !== undefined && lastOwnerSignature !== current) {
      error = '';
    }
    lastOwnerSignature = current;
  });

  // An action error may be the stale connectivity result of a local-service
  // outage. Clear it only after Settings observed that outage and a later
  // refresh succeeded again; a rejection while reads stay healthy is kept
  // across identical polls until the device state changes.
  let outageSeen = false;
  let previousLoadError = '';
  $effect(() => {
    const current = loadError;
    if (current) {
      outageSeen = true;
    } else if (outageSeen && previousLoadError) {
      error = '';
      outageSeen = false;
    }
    previousLoadError = current;
  });

  const devices = $derived([
    ...owner.clients.map((client) => ({
      id: client.deviceId,
      name: client.displayName,
      platform: client.platform,
      connected: true,
      summary:
        client.watches > 0
          ? `${client.watches} active ${client.watches === 1 ? 'watch' : 'watches'}`
          : 'Connected',
      revocable:
        allowRevoke &&
        owner.pairedDevices.some((device) => device.deviceId === client.deviceId && !device.revoked)
    })),
    ...owner.pairedDevices
      .filter((device) => !owner.clients.some((client) => client.deviceId === device.deviceId))
      .map((device) => ({
        id: device.deviceId,
        name: device.displayName,
        platform: device.platform,
        connected: false,
        summary: device.revoked ? 'Revoked' : 'Offline',
        revocable: allowRevoke && !device.revoked
      }))
  ]);

  async function act(kind: 'disconnect' | 'revoke', id: string, name: string) {
    if (busy) return;
    busy = true;
    error = '';
    try {
      const confirmed = await bridge.confirmNative(
        kind === 'revoke' ? 'Revoke device access?' : 'Disconnect device?',
        kind === 'revoke'
          ? `${name} must pair again before it can reconnect.`
          : `${name} will lose its current connections and watches. It can reconnect using its existing pairing.`
      );
      if (!confirmed) return;
      if (kind === 'revoke') await bridge.revokeDevice(id);
      else await bridge.disconnectDevice(id);
      await onChange();
    } catch (cause) {
      error = safeDetail(cause);
    } finally {
      busy = false;
    }
  }
</script>

<section aria-labelledby="devices-heading">
  <h2 class="group-heading" id="devices-heading">Devices</h2>
  {#if error}<p class="group-detail" role="alert">{error}</p>{/if}
  {#if devices.length}
    <ul class="inset-group device-list">
      {#each devices as device (device.id)}
        <li class="inset-row">
          <div class="row-copy">
            <strong>
              {#if device.connected}<span class="status-dot" data-ready="true"></span>{/if}
              {device.name}
            </strong>
            <small>{device.platform} · {device.summary}</small>
          </div>
          <div class="row-actions">
            {#if device.connected}
              <Button
                size="sm"
                variant="ghost"
                disabled={busy}
                aria-label={`Disconnect ${device.name}`}
                onclick={() => act('disconnect', device.id, device.name)}
              >
                Disconnect
              </Button>
            {/if}
            {#if device.revocable}
              <Button
                size="sm"
                variant="danger-ghost"
                disabled={busy}
                aria-label={`Revoke access for ${device.name}`}
                onclick={() => act('revoke', device.id, device.name)}
              >
                Revoke
              </Button>
            {/if}
          </div>
        </li>
      {/each}
    </ul>
  {:else}
    <p class="inset-group inset-row">No devices connected.</p>
  {/if}
</section>
