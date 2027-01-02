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
  import {
    LEGACY_RELAY_HINT,
    normalizeDisplayName,
    serverConfigured,
    serverDisplayName,
    serverOrigin
  } from '../lib/standalone';
  import StandaloneEnrollModal from '../components/StandaloneEnrollModal.svelte';
  import StatusBar from '../components/StatusBar.svelte';

  let settings = $state<ServiceSettings | null>(null);
  let snapshot = $state<RuntimeSnapshot | null>(null);
  let diagnostics = $state<DiagnosticsEndpoint | null>(null);
  let error = $state('');
  let nameDraft = $state('');
  let nameDirty = $state(false);
  let renameError = $state<string | undefined>(undefined);
  // The server binding the current rename failure belongs to. A successful
  // switch/disconnect or a refresh that observes another binding clears it.
  let renameErrorBinding: string | undefined;
  let enrollOpen = $state(false);
  let busy = $state(false);
  let connectionHeading = $state<HTMLHeadingElement | null>(null);
  let currentRequest = 0;
  let destroyed = false;

  const standalone = $derived(settings?.mode === 'standalone');
  const legacy = $derived(settings?.legacyStandaloneRelay === true);
  const configured = $derived(settings ? serverConfigured(settings) : false);
  const origin = $derived(settings ? serverOrigin(settings) : '');
  const displayName = $derived(settings ? serverDisplayName(settings) : '');
  const caConfigured = $derived(settings?.standalone?.caConfigured === true);
  // The input has no code-unit maxlength (that would cut Unicode names at 60
  // characters), so explain why Save is disabled while the draft is invalid.
  const nameInvalid = $derived(nameDirty && normalizeDisplayName(nameDraft) === null);

  function bindingKey(value: ServiceSettings | null): string {
    if (!value) return 'unknown';
    if (value.legacyStandaloneRelay) return 'legacy';
    const server = value.standalone;
    if (!server) return `${value.mode}:none`;
    return [
      value.mode,
      server.accessOrigin,
      server.hostId ?? '',
      server.authorityId ?? '',
      server.displayName ?? '',
      server.caConfigured ? 'ca' : 'system'
    ].join('\u0000');
  }

  function clearRenameError() {
    renameError = undefined;
    renameErrorBinding = undefined;
  }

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
      if (!nameDirty) nameDraft = service.value.standalone?.displayName ?? '';
      if (renameError !== undefined && renameErrorBinding !== bindingKey(service.value)) {
        clearRenameError();
      }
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
        ? 'This computer will stop using the self-hosted server.'
        : 'This computer will use a self-hosted WhaleRein Access server.';
      if (!(await bridge.confirmNative(title, message + liveDeviceImpact(owner.clients.length))))
        return;
      await bridge.switchServiceMode(mode, settings.cloudEnvironment);
      nameDirty = false;
      clearRenameError();
      await refresh();
      // A fresh Standalone profile has no server yet: offer enrollment right away.
      if (mode === 'standalone' && !settings?.standalone) enrollOpen = true;
    } catch (cause) {
      toast.error(safeDetail(cause));
    } finally {
      busy = false;
    }
  }

  async function rename(event: SubmitEvent) {
    event.preventDefault();
    if (busy) return;
    const name = normalizeDisplayName(nameDraft);
    if (!name) {
      renameError = 'Enter a display name of 64 bytes or fewer.';
      renameErrorBinding = bindingKey(settings);
      return;
    }
    busy = true;
    clearRenameError();
    try {
      await bridge.updateStandaloneDisplayName(name);
      nameDirty = false;
      clearRenameError();
      await refresh();
    } catch (cause) {
      renameError = safeDetail(cause);
      renameErrorBinding = bindingKey(settings);
    } finally {
      busy = false;
    }
  }

  async function disconnectServer() {
    if (busy) return;
    busy = true;
    try {
      const owner = await bridge.ownerSnapshot();
      if (
        !(await bridge.confirmNative(
          'Disconnect the self-hosted server?',
          `This Hub will stop relaying through ${displayName || 'the self-hosted server'}.${liveDeviceImpact(owner.clients.length)}`
        ))
      )
        return;
      await bridge.disconnectStandaloneServer();
      nameDirty = false;
      clearRenameError();
      await refresh();
    } catch (cause) {
      toast.error(safeDetail(cause));
    } finally {
      busy = false;
    }
  }

  function openEnroll() {
    enrollOpen = true;
  }

  async function enrolled() {
    // A completed enrollment is a new server binding; a rename failure from
    // the previous one must not linger beside the fresh profile.
    clearRenameError();
    nameDirty = false;
    await refresh();
  }

  async function retryRefresh() {
    await refresh();
    if (!error) {
      await tick();
      connectionHeading?.focus();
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
    {#if error}
      <Notice tone="danger" live>{error}</Notice>
      <Button size="sm" variant="secondary" onclick={retryRefresh}>Retry</Button>
    {/if}
    {#if settings}
      <section aria-labelledby="connection-heading">
        <h2
          id="connection-heading"
          class="group-heading"
          tabindex="-1"
          bind:this={connectionHeading}
        >
          Connection
        </h2>
        <div class="inset-group">
          <div class="inset-row">
            <div class="row-copy">
              <strong>{standalone ? 'Self-hosted (Standalone)' : 'WhaleRein Cloud'}</strong>
              {#if !standalone}<small>
                  Use Standalone only for a self-hosted WhaleRein Access server.
                </small>{/if}
            </div>
            <Button size="sm" variant="secondary" disabled={busy} onclick={switchMode}>
              {standalone ? 'Use Cloud' : 'Switch to Standalone'}
            </Button>
          </div>
          {#if standalone}
            {#if legacy}
              <div class="inset-row">
                <div class="row-copy">
                  <strong>
                    <span class="status-dot status-dot--warning"></span> Older relay configuration
                  </strong>
                  <small>{LEGACY_RELAY_HINT}</small>
                </div>
                <div class="row-actions">
                  <Button size="sm" disabled={busy} onclick={openEnroll}>
                    Re-enroll with a new code
                  </Button>
                </div>
              </div>
            {:else if !settings.standalone}
              <div class="inset-row">
                <div class="row-copy">
                  <strong>No self-hosted server connected</strong>
                  <small>Enroll this Hub with a code from your server to use Standalone.</small>
                </div>
                <div class="row-actions">
                  <Button size="sm" disabled={busy} onclick={openEnroll}>Connect server…</Button>
                </div>
              </div>
            {:else}
              <div class="inset-row">
                <div class="row-copy">
                  <strong>
                    <span class="status-dot" data-ready={configured}></span>
                    {origin}
                  </strong>
                  <small>Display name · {displayName}</small>
                  <small>
                    {caConfigured
                      ? 'Custom CA certificate imported'
                      : 'Uses the system certificate trust store'}
                  </small>
                </div>
                <div class="row-actions">
                  <Button size="sm" variant="secondary" disabled={busy} onclick={openEnroll}>
                    Change server or CA…
                  </Button>
                  <Button
                    size="sm"
                    variant="danger-ghost"
                    disabled={busy}
                    onclick={disconnectServer}
                  >
                    Disconnect server…
                  </Button>
                </div>
              </div>
              <form class="inset-row rename-form" onsubmit={rename}>
                <div class="row-copy">
                  <label for="display-name">Display name</label>
                  {#if renameError || nameInvalid}
                    <small id="rename-error" role="alert">
                      {renameError || 'Enter a display name of 64 bytes or fewer.'}
                    </small>
                  {/if}
                </div>
                <div class="row-copy rename-field">
                  <Input
                    id="display-name"
                    bind:value={nameDraft}
                    autocomplete="off"
                    disabled={busy}
                    oninput={() => {
                      nameDirty = true;
                    }}
                    aria-describedby={renameError || nameInvalid ? 'rename-error' : undefined}
                    aria-invalid={Boolean(renameError || nameInvalid)}
                  />
                </div>
                <Button
                  size="sm"
                  variant="secondary"
                  type="submit"
                  disabled={busy || !nameDirty || !normalizeDisplayName(nameDraft)}
                >
                  Save name
                </Button>
              </form>
            {/if}
          {/if}
        </div>
        {#if standalone && !legacy && settings.standalone}
          <p class="group-detail">
            Lost a computer or away from it? Run whalerein-access hosts list / revoke or devices
            list / revoke on the server.
          </p>
        {/if}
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

<StandaloneEnrollModal
  bind:open={enrollOpen}
  defaultDisplayName={settings?.hostName ?? 'WhaleRein Hub'}
  onEnrolled={enrolled}
/>

<style>
  .rename-field {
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
