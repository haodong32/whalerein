<script lang="ts">
  import { Button, Notice } from '@whalerein/ui';
  import type { OwnerSnapshot, ServiceSettings } from '../lib/bridge.types';
  import {
    LEGACY_RELAY_HINT,
    serverConfigured,
    serverDisplayName,
    serverOrigin
  } from '../lib/standalone';
  import OwnerConnections from './OwnerConnections.svelte';

  /**
   * Standalone server status, local display name, pairing entry and the devices
   * paired with this Hub. Cloud account state never flows through here.
   */
  let {
    settings,
    owner,
    busy,
    loadError = '',
    onPair,
    onEnroll,
    onOwnerChange
  }: {
    settings: ServiceSettings;
    owner: OwnerSnapshot | null;
    busy: boolean;
    loadError?: string;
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
            {displayName}
          </strong>
          <small>{origin}</small>
        </div>
        <div class="row-actions">
          <Button size="sm" disabled={busy || !configured} onclick={onPair}>Pair new device</Button>
        </div>
      </div>
    </div>
  {/if}
  {#if settings.error}<Notice tone="danger" live>{settings.error}</Notice>{/if}
</section>

{#if owner && settings.standalone && !legacy}
  <OwnerConnections {owner} allowRevoke {loadError} onChange={onOwnerChange} />
{/if}
