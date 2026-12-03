<script lang="ts">
  import { AlertDialog, Badge, Button, Card } from '@whalerein/ui';
  import { bridge, safeDetail, type OwnerSnapshot } from '../lib/bridge';
  import { formatErrorTime, formatUptime } from '../lib/format';

  let {
    owner,
    allowRevoke,
    onChange
  }: {
    owner: OwnerSnapshot;
    allowRevoke: boolean;
    onChange: () => Promise<void>;
  } = $props();

  type DeviceAction = { id: string; name: string; kind: 'disconnect' | 'revoke' };
  let action = $state<DeviceAction | null>(null);
  let confirmOpen = $state(false);
  let busy = $state(false);
  let error = $state<string | undefined>(undefined);

  function ask(id: string, name: string, kind: DeviceAction['kind']) {
    action = { id, name, kind };
    error = undefined;
    confirmOpen = true;
  }

  async function confirm() {
    if (!action || busy) return;
    busy = true;
    try {
      if (action.kind === 'disconnect') await bridge.disconnectDevice(action.id);
      else await bridge.revokeDevice(action.id);
      await onChange();
      confirmOpen = false;
    } catch (cause) {
      error = safeDetail(cause);
    } finally {
      busy = false;
    }
  }

  function elapsed(value: number | null): string {
    return value === null
      ? 'Unknown'
      : formatUptime(Math.max(0, Math.floor((Date.now() - value) / 1000)));
  }
</script>

<Card class="connections-card">
  <h2 class="card-heading">Connections</h2>
  {#if owner.clients.length === 0}
    <p>No devices connected.</p>
  {:else}
    <ul class="devices">
      {#each owner.clients as device (device.deviceId)}
        <li>
          <h3>{device.displayName}</h3>
          <p>Device-reported name · {device.platform}</p>
          <dl>
            <div>
              <dt>Connected for</dt>
              <dd>{elapsed(device.connectedAt)}</dd>
            </div>
            <div>
              <dt>Last activity</dt>
              <dd>{formatErrorTime(device.lastActivity ?? 0)}</dd>
            </div>
            <div>
              <dt>Agents</dt>
              <dd>{device.agents.map((agent) => agent.name).join(', ') || 'None'}</dd>
            </div>
            <div>
              <dt>Sessions</dt>
              <dd>{device.sessions}</dd>
            </div>
            <div>
              <dt>Watches</dt>
              <dd>{device.watches}</dd>
            </div>
          </dl>
          <Button
            variant="secondary"
            size="sm"
            aria-label={`Disconnect ${device.displayName}`}
            onclick={() => ask(device.deviceId, device.displayName, 'disconnect')}
          >
            Disconnect
          </Button>
        </li>
      {/each}
    </ul>
  {/if}
  <h3>Paired devices</h3>
  {#if owner.pairedDevices.length === 0}
    <p>No paired devices.</p>
  {:else}
    <ul class="devices">
      {#each owner.pairedDevices as device (device.deviceId)}
        <li>
          <div class="device-heading">
            <h4>{device.displayName}</h4>
            <Badge tone={device.revoked ? 'neutral' : device.connected ? 'success' : 'info'}>
              {device.revoked ? 'Revoked' : device.connected ? 'Connected' : 'Offline'}
            </Badge>
          </div>
          <p>Device-reported name · {device.platform}</p>
          <p>Last activity {formatErrorTime(device.lastActivity ?? 0)}</p>
          {#if allowRevoke && !device.revoked}
            <Button
              variant="danger-ghost"
              size="sm"
              aria-label={`Revoke access for ${device.displayName}`}
              onclick={() => ask(device.deviceId, device.displayName, 'revoke')}
            >
              Revoke access
            </Button>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}
</Card>

<AlertDialog
  bind:open={confirmOpen}
  title={action?.kind === 'revoke' ? 'Revoke device access?' : 'Disconnect device?'}
  description={action?.kind === 'revoke'
    ? `${action.name} will lose access. The device must pair again before it can reconnect.`
    : `${action?.name ?? 'The device'} will lose its current connections and watches. It can reconnect using its existing pairing.`}
  confirmLabel={action?.kind === 'revoke' ? 'Revoke access' : 'Disconnect'}
  cancelLabel="Keep access"
  {busy}
  {error}
  onConfirm={confirm}
/>

<style>
  .devices {
    list-style: none;
    padding: 0;
    margin: 0.75rem 0 1.25rem;
    display: grid;
    gap: 0.75rem;
  }
  li {
    border-block-start: 1px solid var(--line);
    padding-block-start: 0.75rem;
  }
  h3,
  h4,
  p {
    margin: 0 0 0.35rem;
  }
  dl {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(8rem, 1fr));
    gap: 0.5rem;
  }
  dt {
    font-weight: 600;
  }
  dd {
    margin: 0;
    overflow-wrap: anywhere;
  }
  .device-heading {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 0.5rem;
  }
</style>
