<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { AlertDialog, Badge, Button, Card, Notice, toast } from '@whalerein/ui';
  import { bridge, safeDetail, type CloudRecovery, type HubStatus, type Source } from '../lib/bridge';
  import SourceRow from '../components/SourceRow.svelte';
  import WindowHeader from '../components/WindowHeader.svelte';

  let phase = $state<'loading' | 'ready' | 'error'>('loading');
  let status = $state<HubStatus | null>(null);
  let sources = $state<Source[]>([]);
  let errorText = $state('');
  let checking = $state(false);
  let refreshing = $state(false);
  let attaching = $state<string | null>(null);
  let quitOpen = $state(false);
  let quitting = $state(false);
  let quitError = $state<string | undefined>(undefined);
  let recovery = $state<CloudRecovery | null>(null);
  let recovering = $state(false);

  const visibleSources = $derived(sources.filter((source) => source.install !== 'notInstalled'));
  const liveCount = $derived(visibleSources.filter((source) => source.live).length);
  const allOffline = $derived(visibleSources.length > 0 && liveCount === 0);
  const mode = $derived(status?.mode ?? null);
  const modeLabel = $derived(
    mode === 'cloud' ? 'Cloud' : mode === 'standalone' ? 'Standalone' : 'Not configured'
  );
  const authorityLabel = $derived(status?.authorityLabel ?? 'Not reported');
  const connectionLabel = $derived.by(() => {
    if (!status) return 'Unknown';
    if (!status.enrolled) return 'Not paired';
    if (liveCount > 0) return 'Connected';
    return 'Waiting for agents';
  });
  const serviceDescription = $derived.by(() => {
    if (mode === 'cloud')
      return 'Signed in through WhaleRein Cloud. Eligible devices open this Hub without pairing.';
    if (mode === 'standalone') return 'Paired devices are approved once from this computer.';
    return 'Choose Cloud or Standalone from the WhaleRein Hub tray.';
  });

  async function load(quiet = false) {
    if (!quiet) phase = 'loading';
    try {
      const [nextStatus, nextSources] = await Promise.all([bridge.status(), bridge.listSources()]);
      status = nextStatus;
      sources = nextSources;
      errorText = '';
      phase = 'ready';
    } catch (error) {
      errorText = safeDetail(error);
      phase = 'error';
    }
  }

  async function refreshStatus() {
    if (checking) return;
    checking = true;
    try {
      status = await bridge.status();
      toast.success('Service status refreshed');
    } catch (error) {
      toast.error('Service status is unavailable', { description: safeDetail(error) });
    } finally {
      checking = false;
    }
  }

  async function addOrRefresh() {
    if (refreshing) return;
    refreshing = true;
    try {
      const [nextStatus, nextSources] = await Promise.all([
        bridge.status(),
        bridge.refreshSources()
      ]);
      status = nextStatus;
      sources = nextSources;
      errorText = '';
      phase = 'ready';
      toast.success(nextSources.length ? 'Sources refreshed' : 'No supported agents discovered', {
        description: nextSources.length
          ? 'Installed agents and profiles are up to date.'
          : 'Start Codex or DSH Web, then add or refresh sources again.'
      });
    } catch (error) {
      toast.error('Sources could not be refreshed', { description: safeDetail(error) });
    } finally {
      refreshing = false;
    }
  }

  async function toggleSharing(source: Source, checked: boolean) {
    const previous = source.checked;
    source.checked = checked;
    try {
      await bridge.setChecked(source.registration, checked);
      toast.success(checked ? 'Sharing enabled' : 'Sharing paused', {
        description: source.label
      });
    } catch (error) {
      source.checked = previous;
      toast.error('Sharing could not be updated', { description: safeDetail(error) });
    }
  }

  async function attach(source: Source) {
    if (attaching) return;
    attaching = source.registration;
    try {
      await bridge.attachSource(source.registration);
      toast.success('Attachment requested', { description: source.label });
      try {
        sources = await bridge.listSources();
      } catch {
        // The row keeps its previous projection until the next refresh.
      }
    } catch (error) {
      toast.error('The source could not be attached', { description: safeDetail(error) });
    } finally {
      attaching = null;
    }
  }

  async function recoverCredential() {
    recovering = true;
    try {
      recovery = await bridge.beginCloudRecovery();
    } catch (error) {
      toast.error('Recovery could not start', { description: safeDetail(error) });
    } finally {
      recovering = false;
    }
  }

  async function openPairing() {
    try {
      await bridge.openPairingWindow();
    } catch (error) {
      toast.error('The pairing window could not open', { description: safeDetail(error) });
    }
  }

  async function closeWindow() {
    try {
      await bridge.closeWindow('settings');
    } catch (error) {
      toast.error('The window could not close', { description: safeDetail(error) });
    }
  }

  async function confirmQuit() {
    quitting = true;
    quitError = undefined;
    try {
      await bridge.quitHub();
    } catch (error) {
      quitError = safeDetail(error);
    } finally {
      quitting = false;
    }
  }

  function onKeydown(event: KeyboardEvent) {
    if (event.key !== 'Escape' || event.defaultPrevented || quitOpen) return;
    event.preventDefault();
    void closeWindow();
  }

  onMount(() => {
    void tick().then(() => document.getElementById('window-title')?.focus());
    void load();
  });
</script>

<svelte:window onkeydown={onKeydown} />

<main class="hub-window" aria-labelledby="window-title" data-phase={phase}>
  <WindowHeader
    eyebrow="Settings"
    title="WhaleRein Hub"
    subtitle="Local agent access from the system tray."
  />

  {#if phase === 'loading'}
    <Notice loading title="Loading WhaleRein Hub" live>
      Reading display-safe status from the local service…
    </Notice>
  {:else if phase === 'error'}
    <Notice tone="danger" title="WhaleRein Hub couldn't load settings" live>
      <p>{errorText}</p>
      <p class="remediation">
        Quit and reopen WhaleRein Hub, or restart its local service, then try again.
      </p>
    </Notice>
    <div class="state-actions">
      <Button onclick={() => load()}>Try again</Button>
    </div>
  {:else if status}
    <Card title="Service" description={serviceDescription}>
      <div class="fact-grid">
        <div class="fact">
          <span class="fact-label">Mode</span>
          <span class="fact-value">{modeLabel}</span>
        </div>
        {#if mode === 'cloud'}
          <div class="fact">
            <span class="fact-label">Account / workspace</span>
            <span class="fact-value">{authorityLabel}</span>
          </div>
          <div class="fact">
            <span class="fact-label">Enrollment</span>
            <span class="fact-value inline">
              <Badge tone={status.enrolled ? 'success' : 'warning'}>
                {status.enrolled ? 'Enrolled' : 'Not enrolled'}
              </Badge>
            </span>
          </div>
        {:else if mode === 'standalone'}
          <div class="fact">
            <span class="fact-label">Host ID</span>
            <span class="fact-value">{authorityLabel}</span>
          </div>
          <div class="fact">
            <span class="fact-label">Server</span>
            <span class="fact-value">Local · this device</span>
          </div>
          <div class="fact">
            <span class="fact-label">Connection</span>
            <span class="fact-value inline">
              <Badge tone={status.enrolled ? (liveCount > 0 ? 'success' : 'warning') : 'neutral'}>
                {connectionLabel}
              </Badge>
            </span>
          </div>
        {:else}
          <div class="fact">
            <span class="fact-label">Configuration</span>
            <span class="fact-value">Choose a service from the tray</span>
          </div>
        {/if}
        <div class="fact">
          <span class="fact-label">Version</span>
          <span class="fact-value">
            WhaleRein Hub {status.version} · Protocol {status.protocolVersion}
          </span>
        </div>
      </div>

      {#if mode === 'cloud' && !status.authorityLabel}
        <Notice tone="warning" title="Not signed in">
          Sign in to WhaleRein Cloud from the tray. This window updates after the service is ready.
        </Notice>
      {:else if mode === null}
        <Notice tone="info" title="No service configured">
          Choose Cloud or Standalone from the WhaleRein Hub tray. This window updates when the
          service is ready.
        </Notice>
      {/if}

      <div class="card-actions">
        <Button
          variant="secondary"
          size="sm"
          loading={checking}
          loadingLabel="Refreshing…"
          onclick={refreshStatus}
        >
          Refresh status
        </Button>
        <Button
          variant={mode === 'standalone' ? 'primary' : 'secondary'}
          size="sm"
          onclick={openPairing}
        >
          Standalone device pairing
        </Button>
      </div>
    </Card>

    <Card title="Sources" description="Installed agents and profiles discovered on this computer.">
      <div class="source-toolbar">
        <Badge tone="neutral" aria-live="polite">
          {visibleSources.length}
          {visibleSources.length === 1 ? 'source' : 'sources'}
        </Badge>
        <Button
          variant="secondary"
          size="sm"
          loading={refreshing}
          loadingLabel="Refreshing…"
          onclick={addOrRefresh}
        >
          Add or refresh sources
        </Button>
      </div>

      {#if allOffline}
        <Notice tone="warning" title="All discovered agents are offline">
          Last known identities stay listed. Start the agent or check its connection, then add or
          refresh sources.
        </Notice>
      {/if}

      {#if visibleSources.length === 0}
        <div class="empty-state">
          <p class="empty-title">No supported agents discovered</p>
          <p>
            Start Codex or DSH Web on this computer, then add or refresh sources. WhaleRein Hub
            never installs agent products.
          </p>
        </div>
      {:else}
        <ul class="source-list">
          {#each visibleSources as source, index (source.registration)}
            <SourceRow
              {source}
              {index}
              attaching={attaching === source.registration}
              onToggle={toggleSharing}
              onAttach={attach}
            />
          {/each}
        </ul>
      {/if}
    </Card>

    <Card>
      <h2>Cloud credential recovery</h2>
      <p class="privacy-note">
        If this Hub lost its Cloud broker credential, approve a recovery in the
        browser. The recovered credential is written for the next start.
      </p>
      <div class="footer-secondary">
        <Button variant="secondary" size="sm" disabled={recovering} onclick={recoverCredential}>
          {recovering ? 'Starting…' : 'Recover Cloud credential'}
        </Button>
        {#if recovery?.approvalUrl}
          <a href={recovery.approvalUrl} target="_blank" rel="noreferrer">Open approval page</a>
        {/if}
        {#if recovery}
          <Badge tone={recovery.status === 'recovered' ? 'success' : recovery.status === 'failed' ? 'danger' : 'neutral'}>
            {recovery.status}
          </Badge>
        {/if}
      </div>
      {#if recovery?.error}<Notice tone="danger">{recovery.error}</Notice>{/if}
    </Card>

    <footer class="window-footer">
      <div class="footer-secondary">
        <Button variant="ghost" size="sm" onclick={closeWindow}>Close window</Button>
        <Button variant="ghost" size="sm" onclick={() => (quitOpen = true)}>
          Quit WhaleRein Hub
        </Button>
      </div>
      <p class="privacy-note">Only display-safe status is shown in this window.</p>
    </footer>
  {/if}
</main>

<AlertDialog
  bind:open={quitOpen}
  title="Quit WhaleRein Hub?"
  description="Remote access stops, but local agent work continues in its own process."
  confirmLabel="Quit Hub"
  loadingLabel="Quitting…"
  cancelLabel="Keep running"
  busy={quitting}
  error={quitError}
  onConfirm={confirmQuit}
/>
