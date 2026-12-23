<script lang="ts">
  import { Button, Notice } from '@whalerein/ui';
  import type { OwnerSnapshot, ServiceSettings } from '../lib/bridge.types';
  import { formatFingerprint } from '../lib/format';
  import {
    LEGACY_RELAY_HINT,
    serverConfigured,
    serverDisplayName,
    serverOrigin
  } from '../lib/standalone';
  import OwnerConnections from './OwnerConnections.svelte';
  import PairingRequests from './PairingRequests.svelte';

  /**
   * Standalone server status, local display name, pairing entry and the devices
   * paired with this Hub. Cloud account state never flows through here.
   */
  let {
    settings,
    owner,
    busy,
    onPair,
    onEnroll,
    onOwnerChange
  }: {
    settings: ServiceSettings;
    owner: OwnerSnapshot | null;
    busy: boolean;
    onPair: () => Promise<void>;
    onEnroll: () => void;
    onOwnerChange: () => Promise<void>;
  } = $props();

  const configured = $derived(serverConfigured(settings));
  const legacy = $derived(settings.legacyStandaloneRelay);
  const displayName = $derived(serverDisplayName(settings));
  const origin = $derived(serverOrigin(settings));
</script>

<section aria-labelledby="server-heading">
  <h2 id="server-heading" class="group-heading">Self-hosted server</h2>
  {#if legacy}
    <div class="inset-group">
      <div class="inset-row">
        <div class="row-copy">
          <strong>
            <span class="status-dot status-dot--warning"></span> Older relay configuration
          </strong>
          <small>{LEGACY_RELAY_HINT}</small>
        </div>
        <div class="row-actions">
          <Button size="sm" disabled={busy} onclick={onEnroll}>Re-enroll with a new code</Button>
        </div>
      </div>
    </div>
  {:else if !settings.standalone}
    <div class="inset-group">
      <div class="inset-row">
        <div class="row-copy">
          <strong>
            <span class="status-dot"></span> No self-hosted server connected
          </strong>
          <small>
            Connect this Hub to your own WhaleRein Access server with its enrollment code.
          </small>
        </div>
        <div class="row-actions">
          <Button size="sm" disabled={busy} onclick={onEnroll}>Connect server…</Button>
        </div>
      </div>
    </div>
  {:else}
    <div class="inset-group">
      <div class="inset-row">
        <div class="row-copy">
          <strong>
            <span class="status-dot" data-ready={configured}></span>
            Self-hosted server
          </strong>
          <small>{displayName} · {origin}</small>
          {#if settings.fingerprint}
            <small class="server-fingerprint">
              Fingerprint {formatFingerprint(settings.fingerprint)}
            </small>
          {/if}
        </div>
        <div class="row-actions">
          <Button size="sm" disabled={busy || !configured} onclick={onPair}>Pair new device</Button>
        </div>
      </div>
    </div>
    {#if settings.error}<Notice tone="danger" live>{settings.error}</Notice>{/if}
  {/if}
</section>

{#if owner && settings.standalone && !legacy}
  <PairingRequests requests={owner.pairingRequests} onDecision={() => onOwnerChange()} />
  <OwnerConnections {owner} allowRevoke onChange={onOwnerChange} />
  <p class="group-detail">
    Lost a computer or away from it? Run whalerein-access hosts list / revoke or devices list /
    revoke on the server.
  </p>
{/if}
