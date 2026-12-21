<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { Button, Input, Notice, toast } from '@whalerein/ui';
  import {
    bridge,
    safeDetail,
    type DiagnosticsEndpoint,
    type RuntimeSnapshot,
    type ServiceSettings
  } from '../lib/bridge';
  import { formatFingerprint, formatUptime, snapshotUptimeSeconds } from '../lib/format';
  import { copyText, liveDeviceImpact } from '../lib/desktop';
  import StatusBar from '../components/StatusBar.svelte';

  let settings = $state<ServiceSettings | null>(null);
  let snapshot = $state<RuntimeSnapshot | null>(null);
  let diagnostics = $state<DiagnosticsEndpoint | null>(null);
  let error = $state('');
  let relayError = $state<string | undefined>(undefined);
  let relay = $state('');
  let relayField: HTMLInputElement | null = $state(null);
  let dirty = $state(false);
  let busy = $state(false);
  let currentRequest = 0;
  let destroyed = false;

  const standalone = $derived(settings?.mode === 'standalone');

  async function refresh() {
    const request = ++currentRequest;
    const [service, runtime, endpoint] = await Promise.allSettled([
      bridge.serviceSettings(),
      bridge.runtimeSnapshot(),
      bridge.diagnosticsEndpoint()
    ]);
    if (destroyed || currentRequest !== request) return;
    if (service.status === 'fulfilled') {
      settings = service.value;
      if (!dirty) relay = service.value.standaloneRelay ?? '';
      error = '';
    } else {
      error = safeDetail(service.reason);
    }
    if (runtime.status === 'fulfilled') snapshot = runtime.value;
    if (endpoint.status === 'fulfilled') diagnostics = endpoint.value;
  }

  async function switchMode() {
    if (!settings || busy) return;
    const mode = standalone ? 'cloud' : 'standalone';
    busy = true;
    try {
      const owner = await bridge.ownerSnapshot();
      const title = standalone ? 'Use WhaleRein Cloud?' : 'Switch to Standalone?';
      const message = standalone
        ? 'This computer will stop using the Standalone relay.'
        : 'This computer will use your configured relay instead of WhaleRein Cloud.';
      if (!(await bridge.confirmNative(title, message + liveDeviceImpact(owner.clients.length))))
        return;
      await bridge.switchServiceMode(mode, settings.cloudEnvironment);
      dirty = false;
      relayError = undefined;
      await refresh();
      await tick();
      if (mode === 'standalone' && !settings.standaloneRelay) relayField?.focus();
    } catch (cause) {
      toast.error(safeDetail(cause));
    } finally {
      busy = false;
    }
  }

  async function saveRelay(event: SubmitEvent) {
    event.preventDefault();
    if (busy) return;
    busy = true;
    relayError = undefined;
    try {
      await bridge.setStandaloneRelay(relay.trim());
      dirty = false;
      await refresh();
    } catch (cause) {
      relayError = safeDetail(cause);
    } finally {
      busy = false;
    }
  }

  async function exportDiagnostics() {
    if (busy) return;
    busy = true;
    try {
      if (await bridge.exportDiagnostics()) toast.success('Diagnostics exported.');
    } catch (cause) {
      toast.error(safeDetail(cause));
    } finally {
      busy = false;
    }
  }

  async function openLogs() {
    try {
      await bridge.openLogsFolder();
    } catch (cause) {
      toast.error(safeDetail(cause));
    }
  }

  onMount(() => {
    let unsubscribe: (() => void) | undefined;
    void bridge
      .onStateChanged(refresh)
      .then((stop) => {
        if (destroyed) stop();
        else unsubscribe = stop;
      })
      .catch(() => {});
    void refresh();
    return () => {
      destroyed = true;
      unsubscribe?.();
    };
  });
</script>

<svelte:window onfocus={() => void refresh()} />

<main class="hub-window">
  <h1 class="sr-only">Advanced</h1>
  <div class="hub-content">
    {#if error}<Notice tone="danger" live>{error}</Notice>{/if}
    {#if settings}
      <section aria-labelledby="connection-heading">
        <h2 id="connection-heading" class="group-heading">Connection</h2>
        <div class="inset-group">
          <div class="inset-row">
            <div class="row-copy">
              <strong>{standalone ? 'Standalone' : 'WhaleRein Cloud'}</strong>
              {#if !standalone}<small>
                  Use Standalone only for self-hosted or local relays.
                </small>{/if}
            </div>
            <Button size="sm" variant="secondary" disabled={busy} onclick={switchMode}>
              {standalone ? 'Use Cloud' : 'Switch to Standalone'}
            </Button>
          </div>
          {#if standalone}
            <form class="inset-row relay-form" onsubmit={saveRelay}>
              <div class="row-copy">
                <label for="relay-address">Relay address</label>
                {#if !settings.standaloneRelay}<small>Relay address unset</small>{/if}
              </div>
              <div class="row-copy relay-field">
                <Input
                  id="relay-address"
                  placeholder="host:port"
                  autocomplete="off"
                  bind:ref={relayField}
                  bind:value={relay}
                  oninput={() => {
                    dirty = true;
                  }}
                  aria-describedby={relayError ? 'relay-error' : undefined}
                  aria-invalid={Boolean(relayError)}
                />
                {#if relayError}<small id="relay-error" role="alert">{relayError}</small>{/if}
              </div>
              <Button
                size="sm"
                variant="secondary"
                type="submit"
                disabled={busy || (!dirty && !settings.error)}
              >
                Apply
              </Button>
            </form>
          {/if}
        </div>
        {#if settings.error}<Notice tone="danger" live>{settings.error}</Notice>{/if}
      </section>

      <section aria-labelledby="host-heading">
        <h2 id="host-heading" class="group-heading">Host</h2>
        <dl class="inset-group host-facts">
          <div class="inset-row">
            <dt>Host ID</dt>
            <dd>
              <code>{settings.hostId ?? 'Unavailable'}</code>
              {#if settings.hostId}
                <Button
                  size="sm"
                  variant="secondary"
                  onclick={() => copyText(settings?.hostId ?? '', 'Host ID')}
                >
                  Copy Host ID
                </Button>
              {/if}
            </dd>
          </div>
          <div class="inset-row">
            <dt>Fingerprint</dt>
            <dd>
              <code>
                {settings.fingerprint ? formatFingerprint(settings.fingerprint) : 'Unavailable'}
              </code>
            </dd>
          </div>
          <div class="inset-row">
            <dt>Version</dt>
            <dd>
              <code>
                {snapshot ? `${snapshot.build.version} (${snapshot.build.target})` : 'Unavailable'}
              </code>
            </dd>
          </div>
          <div class="inset-row">
            <dt>Uptime</dt>
            <dd>
              <code>
                {snapshot ? formatUptime(snapshotUptimeSeconds(snapshot)) : 'Unavailable'}
              </code>
            </dd>
          </div>
        </dl>
      </section>

      <section aria-labelledby="diagnostics-heading">
        <h2 id="diagnostics-heading" class="group-heading">Diagnostics</h2>
        <div class="inset-group">
          <div class="inset-row">
            <div class="row-copy">
              <strong>Runtime diagnostics</strong>
              <small>{diagnostics?.endpoint ?? 'Endpoint unavailable'}</small>
            </div>
            <Button size="sm" variant="secondary" disabled={busy} onclick={exportDiagnostics}>
              Export
            </Button>
          </div>
          <div class="inset-row">
            <div class="row-copy">
              <strong>Logs</strong>
              <small>Redacted local runtime logs</small>
            </div>
            <Button size="sm" variant="ghost" disabled={busy} onclick={openLogs}>
              Open folder
            </Button>
          </div>
          {#if snapshot?.recentErrors.length}
            <details class="inset-row diagnostic-errors">
              <summary>Recent errors ({snapshot.recentErrors.length})</summary>
              <ul>
                {#each snapshot.recentErrors as item}
                  <li><code>{item.code}</code> · {item.message}</li>
                {/each}
              </ul>
            </details>
          {/if}
        </div>
      </section>
    {:else if !error}
      <p role="status">Loading Hub…</p>
    {/if}
  </div>
  <StatusBar version={snapshot?.build.version} hostname={settings?.hostName} />
</main>

<style>
  .relay-field {
    flex: 1 1 8rem;
  }
  .host-facts {
    margin: 0;
  }
  dt {
    color: var(--wr-text-muted);
    font-weight: 500;
  }
  dd {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: end;
    gap: 8px;
    min-width: 0;
    margin: 0;
  }
  dd code {
    font-family: var(--hub-mono);
    font-size: 12px;
    overflow-wrap: anywhere;
  }
  .diagnostic-errors {
    display: block;
  }
  .diagnostic-errors ul {
    margin-block-end: 0;
    overflow-wrap: anywhere;
  }
</style>
