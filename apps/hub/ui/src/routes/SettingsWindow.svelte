<script lang="ts">
  import { onDestroy, onMount, tick } from 'svelte';
  import {
    AlertDialog,
    Badge,
    Button,
    Card,
    Notice,
    RadioGroup,
    Select,
    Switch,
    toast
  } from '@whalerein/ui';
  import {
    bridge,
    safeDetail,
    type CloudEnvironment,
    type CloudRecovery,
    type HubStatus,
    type ServiceMode,
    type ServiceSettings,
    type Source
  } from '../lib/bridge';
  import {
    environmentLabel,
    isSourceActive,
    remoteAccessLabel,
    remoteAccessState,
    remoteAccessTone,
    serviceModeLabel,
    sortSources,
    withNextAction
  } from '../lib/format';
  import SourceRow from '../components/SourceRow.svelte';
  import WindowHeader from '../components/WindowHeader.svelte';

  type EnrollmentPhase = 'idle' | 'starting' | 'waiting' | 'approved' | 'error';

  const MODE_OPTIONS = [
    { value: 'standalone', label: 'Standalone' },
    { value: 'cloud', label: 'Cloud' }
  ];
  const ENVIRONMENT_OPTIONS = [
    { value: 'local', label: 'Local' },
    { value: 'staging', label: 'Staging' },
    { value: 'production', label: 'Production' }
  ];
  const ENROLLMENT_POLL_INTERVAL_MS = 5000;
  const ENROLLMENT_MAX_POLLS = 120;

  let phase = $state<'loading' | 'ready' | 'error'>('loading');
  let status = $state<HubStatus | null>(null);
  let settings = $state<ServiceSettings | null>(null);
  let settingsError = $state('');
  let sources = $state<Source[]>([]);
  let errorText = $state('');
  let refreshing = $state(false);
  let pendingSourceId = $state<string | null>(null);
  let sourceErrors = $state<Record<string, string>>({});
  let showInactive = $state(false);
  let quitOpen = $state(false);
  let discardOpen = $state(false);
  let pendingAction = $state<'close' | 'quit' | 'restart' | null>(null);
  let quitting = $state(false);
  let quitError = $state<string | undefined>(undefined);
  let recovery = $state<CloudRecovery | null>(null);
  let recovering = $state(false);

  let draftMode = $state<string>('standalone');
  let draftEnvironment = $state<string>('local');
  let applying = $state(false);
  let applyError = $state('');
  let changeApplied = $state(false);
  let advancedOpen = $state(false);
  let connectionSection = $state<HTMLElement | null>(null);

  let enrollmentPhase = $state<EnrollmentPhase>('idle');
  let enrollmentUrl = $state('');
  let enrollmentError = $state('');
  let enrollmentPolling = false;
  let enrollmentTimer: ReturnType<typeof setTimeout> | null = null;
  let enrollmentAttempt = 0;
  let sourcePoll: ReturnType<typeof setInterval> | null = null;

  const mode = $derived(settings?.mode ?? status?.mode ?? null);
  const configuredMode = $derived.by((): ServiceMode | null => {
    const raw = settings?.configuredMode;
    if (raw === 'cloud' || raw === 'standalone') return raw;
    return status?.mode ?? null;
  });
  const savedMode = $derived((configuredMode ?? settings?.mode ?? 'standalone') as ServiceMode);
  const enrolled = $derived(settings?.enrolled ?? status?.enrolled ?? false);
  const available = $derived(status?.available ?? true);
  const dirty = $derived.by(() => {
    if (!settings) return false;
    if (draftMode !== savedMode) return true;
    return draftMode === 'cloud' && draftEnvironment !== settings.cloudEnvironment;
  });
  const restartNeeded = $derived(
    Boolean(settings?.restartRequired) ||
      changeApplied ||
      (configuredMode !== null &&
        mode !== null &&
        configuredMode !== mode &&
        !(configuredMode === 'cloud' && !enrolled))
  );
  const connectionState = $derived(
    remoteAccessState(configuredMode, enrolled, available, restartNeeded)
  );

  const connectionDetail = $derived.by(() => {
    if (connectionState === 'error')
      return 'Restart WhaleRein Hub from the footer, then try again.';
    if (connectionState === 'setup')
      return 'One browser approval connects this Mac to WhaleRein Cloud.';
    if (connectionState === 'restart') {
      return configuredMode === 'cloud'
        ? 'Cloud setup is approved. Restart WhaleRein Hub to finish.'
        : 'Connection changes are saved. Restart WhaleRein Hub to finish.';
    }
    if (connectionState === 'off') return 'Choose how devices reach this Mac.';
    if (configuredMode === 'cloud') {
      return `Connected through WhaleRein Cloud · ${environmentLabel(
        settings?.cloudEnvironment ?? 'local'
      )}`;
    }
    return 'This Mac is ready. Pair a device to connect.';
  });

  const activeSources = $derived(
    sortSources(sources.filter((source) => isSourceActive(source.status)))
  );
  const inactiveSources = $derived(
    sortSources(sources.filter((source) => !isSourceActive(source.status)))
  );
  const visibleSources = $derived(
    showInactive ? [...activeSources, ...inactiveSources] : activeSources
  );
  const hiddenCount = $derived(inactiveSources.length);
  const countLabel = $derived.by(() => {
    const total = sources.length;
    const unit = total === 1 ? 'agent' : 'agents';
    if (visibleSources.length === total) return `${total} ${unit}`;
    return `${visibleSources.length} of ${total} ${unit}`;
  });
  const inactiveLabel = $derived(
    hiddenCount > 0 ? `Show inactive agents (${hiddenCount})` : 'Show inactive agents'
  );
  const hiddenRemoteCount = $derived(
    inactiveSources.filter((source) => source.remoteEnabled).length
  );

  function syncDraft(next: ServiceSettings) {
    draftMode =
      next.configuredMode === 'cloud' || next.configuredMode === 'standalone'
        ? next.configuredMode
        : next.mode;
    draftEnvironment = next.cloudEnvironment;
  }

  function friendlyError(error: unknown): string {
    return withNextAction(safeDetail(error));
  }

  async function load(quiet = false, syncDraftFromSettings = false) {
    if (!quiet) phase = 'loading';
    try {
      const [nextStatus, nextSources, settingsResult] = await Promise.all([
        bridge.status(),
        bridge.listSources(),
        bridge
          .serviceSettings()
          .then((value) => ({ ok: true as const, value }))
          .catch((error: unknown) => ({ ok: false as const, error }))
      ]);
      status = nextStatus;
      sources = nextSources;
      errorText = '';
      if (settingsResult.ok) {
        settings = settingsResult.value;
        settingsError = '';
        if (syncDraftFromSettings) syncDraft(settingsResult.value);
      } else {
        settingsError = safeDetail(settingsResult.error);
      }
      phase = 'ready';
    } catch (error) {
      errorText = safeDetail(error);
      phase = 'error';
    }
  }

  async function addOrRefresh() {
    if (refreshing) return;
    refreshing = true;
    try {
      const [nextStatus, nextSources] = await Promise.all([bridge.status(), bridge.listSources()]);
      status = nextStatus;
      sources = nextSources;
      sourceErrors = {};
      errorText = '';
      phase = 'ready';
      toast.success(nextSources.length ? 'Agents refreshed' : 'No agents found', {
        description: nextSources.length
          ? 'Supported agents on this Mac are listed.'
          : 'Open DSH or Codex, then try again.'
      });
    } catch (error) {
      toast.error('Agents could not be refreshed', { description: friendlyError(error) });
    } finally {
      refreshing = false;
    }
  }

  async function toggleSource(source: Source, enabled: boolean) {
    if (pendingSourceId) return;
    const previousRemote = source.remoteEnabled;
    const previousStatus = source.status;
    pendingSourceId = source.id;
    sourceErrors = { ...sourceErrors, [source.id]: '' };
    source.remoteEnabled = enabled;
    try {
      const next = await bridge.setSourceRemoteEnabled(source.id, enabled);
      sources = next;
      sourceErrors = {};
      const updated = next.find((item) => item.id === source.id);
      if (enabled && updated && !updated.remoteEnabled) {
        toast.success('Set up. Restart DSH to finish.', { description: source.label });
      } else {
        toast.success(enabled ? 'Remote control on' : 'Remote control off', {
          description: source.label
        });
      }
    } catch (error) {
      source.remoteEnabled = previousRemote;
      source.status = previousStatus;
      sourceErrors = { ...sourceErrors, [source.id]: friendlyError(error) };
    } finally {
      pendingSourceId = null;
    }
  }

  async function applyAndRestart() {
    if (applying || !settings) return;
    applying = true;
    applyError = '';
    try {
      if (dirty) {
        settings = await bridge.setServiceMode(
          draftMode as ServiceMode,
          draftEnvironment as CloudEnvironment
        );
        changeApplied = true;
      }
      await bridge.restartHub();
      changeApplied = false;
      stopEnrollmentPolling();
      enrollmentPhase = 'idle';
      enrollmentUrl = '';
      enrollmentError = '';
      await load(true, true);
      toast.success('Settings saved', { description: 'WhaleRein Hub is restarting.' });
    } catch (error) {
      applyError = friendlyError(error);
      toast.error('Settings could not be applied', { description: applyError });
    } finally {
      applying = false;
    }
  }

  async function restartHubOnly() {
    if (applying) return;
    applying = true;
    applyError = '';
    try {
      await bridge.restartHub();
      changeApplied = false;
      await load(true, true);
      toast.success('WhaleRein Hub is restarting');
    } catch (error) {
      applyError = friendlyError(error);
      toast.error('WhaleRein Hub could not restart', { description: applyError });
    } finally {
      applying = false;
    }
  }

  function requestClose() {
    if (dirty) {
      pendingAction = 'close';
      discardOpen = true;
      return;
    }
    void closeWindow();
  }

  function requestQuit() {
    if (dirty) {
      pendingAction = 'quit';
      discardOpen = true;
      return;
    }
    quitOpen = true;
  }

  function requestRestart() {
    if (dirty) {
      pendingAction = 'restart';
      discardOpen = true;
      return;
    }
    void restartHubOnly();
  }

  function discardChanges() {
    if (settings) syncDraft(settings);
    applyError = '';
    toast.success('Unsaved changes discarded');
  }

  function discardAndContinue() {
    const action = pendingAction;
    discardOpen = false;
    pendingAction = null;
    if (settings) syncDraft(settings);
    applyError = '';
    if (action === 'close') void closeWindow();
    else if (action === 'quit') quitOpen = true;
    else if (action === 'restart') void restartHubOnly();
  }

  async function openConnectionSettings() {
    advancedOpen = true;
    await tick();
    connectionSection?.scrollIntoView({ block: 'start', behavior: 'smooth' });
    connectionSection?.focus({ preventScroll: true });
  }

  function stopEnrollmentPolling() {
    if (enrollmentTimer !== null) {
      clearTimeout(enrollmentTimer);
      enrollmentTimer = null;
    }
  }

  function normalizeApprovalUrl(raw: string): string {
    const value = raw.trim();
    if (!value) return '';
    try {
      const url = new URL(value);
      if ((url.protocol === 'https:' || url.protocol === 'http:') && !url.username && !url.password)
        return url.toString();
    } catch {
      // An unusable approval URL is reported instead of rendered.
    }
    return '';
  }

  function normalizeEnrollmentState(state: string): 'approved' | 'error' | 'waiting' {
    const value = state.trim().toLowerCase();
    if (value === 'approved') return 'approved';
    if (
      ['error', 'failed', 'expired', 'denied', 'rejected', 'cancelled', 'canceled'].includes(value)
    )
      return 'error';
    return 'waiting';
  }

  async function markEnrolled() {
    stopEnrollmentPolling();
    enrollmentPhase = 'approved';
    enrollmentError = '';
    try {
      const next = await bridge.serviceSettings();
      settings = next;
      settingsError = '';
      const configured =
        next.configuredMode === 'cloud' || next.configuredMode === 'standalone'
          ? next.configuredMode
          : next.mode;
      const restartPending =
        next.restartRequired ||
        (configured !== next.mode && !(configured === 'cloud' && !next.enrolled));
      if (restartPending) {
        toast.success('Cloud setup approved — restart to finish', {
          description: 'Remote access starts after WhaleRein Hub restarts.'
        });
      } else if (next.enrolled) {
        toast.success('Remote access is on', {
          description: 'Devices can now reach this Mac through WhaleRein Cloud.'
        });
      } else {
        toast.success('Cloud setup approved', {
          description: 'Finish setup in this window.'
        });
      }
    } catch (error) {
      // Never claim the connection is on when the service cannot confirm it.
      settingsError = safeDetail(error);
      toast.success('Cloud setup approved', {
        description: 'Reopen settings to confirm remote access.'
      });
    }
  }

  function scheduleEnrollmentPoll() {
    if (enrollmentAttempt >= ENROLLMENT_MAX_POLLS) {
      enrollmentPhase = 'error';
      enrollmentError = 'Cloud approval is still pending. Finish it in the browser, then retry.';
      return;
    }
    enrollmentAttempt += 1;
    enrollmentTimer = setTimeout(() => {
      enrollmentTimer = null;
      void pollEnrollment();
    }, ENROLLMENT_POLL_INTERVAL_MS);
  }

  async function pollEnrollment() {
    if (enrollmentPolling) return;
    enrollmentPolling = true;
    try {
      const result = await bridge.cloudEnrollmentStatus();
      if (result.approvalUrl) {
        const url = normalizeApprovalUrl(result.approvalUrl);
        if (url) enrollmentUrl = url;
      }
      if (result.error) {
        enrollmentPhase = 'error';
        enrollmentError = withNextAction(result.error);
        stopEnrollmentPolling();
        return;
      }
      const state = normalizeEnrollmentState(result.state);
      if (state === 'approved') {
        await markEnrolled();
        return;
      }
      if (state === 'error') {
        enrollmentPhase = 'error';
        enrollmentError = 'Cloud setup was not approved. Start again when you are ready.';
        stopEnrollmentPolling();
        return;
      }
      enrollmentPhase = 'waiting';
      scheduleEnrollmentPoll();
    } catch (error) {
      enrollmentPhase = 'error';
      enrollmentError = friendlyError(error);
      stopEnrollmentPolling();
    } finally {
      enrollmentPolling = false;
    }
  }

  async function connectCloud() {
    if (!settings || enrollmentPhase === 'starting' || enrollmentPhase === 'waiting') return;
    stopEnrollmentPolling();
    enrollmentAttempt = 0;
    enrollmentError = '';
    enrollmentUrl = '';
    enrollmentPhase = 'starting';
    try {
      const started = await bridge.beginCloudEnrollment(settings.cloudEnvironment);
      if (started.approvalUrl) {
        const url = normalizeApprovalUrl(started.approvalUrl);
        if (url) enrollmentUrl = url;
      }
      if (started.error) {
        enrollmentPhase = 'error';
        enrollmentError = withNextAction(started.error);
        return;
      }
      const state = normalizeEnrollmentState(started.state);
      if (state === 'approved') {
        await markEnrolled();
        return;
      }
      if (state === 'error') {
        enrollmentPhase = 'error';
        enrollmentError = 'Cloud setup was rejected. Contact your Cloud administrator.';
        return;
      }
      enrollmentPhase = 'waiting';
      // Check immediately, then every five seconds for up to ten minutes.
      void pollEnrollment();
    } catch (error) {
      enrollmentPhase = 'error';
      enrollmentError = friendlyError(error);
    }
  }

  async function openApprovalPage() {
    if (!enrollmentUrl) return;
    try {
      await bridge.openExternalUrl(enrollmentUrl);
    } catch (error) {
      toast.error('The approval page could not open', { description: friendlyError(error) });
    }
  }

  async function recoverCredential() {
    if (recovering) return;
    recovering = true;
    try {
      recovery = await bridge.beginCloudRecovery();
    } catch (error) {
      toast.error('Recovery could not start', { description: friendlyError(error) });
    } finally {
      recovering = false;
    }
  }

  async function openRecoveryApproval() {
    if (!recovery?.approvalUrl) return;
    try {
      await bridge.openExternalUrl(recovery.approvalUrl);
    } catch (error) {
      toast.error('The approval page could not open', { description: friendlyError(error) });
    }
  }

  async function openPairing() {
    try {
      await bridge.openPairingWindow();
    } catch (error) {
      toast.error('The pairing window could not open', { description: friendlyError(error) });
    }
  }

  async function closeWindow() {
    try {
      await bridge.closeWindow('settings');
    } catch (error) {
      toast.error('The window could not close', { description: friendlyError(error) });
    }
  }

  async function confirmQuit() {
    quitting = true;
    quitError = undefined;
    try {
      await bridge.quitHub();
    } catch (error) {
      quitError = friendlyError(error);
    } finally {
      quitting = false;
    }
  }

  function onKeydown(event: KeyboardEvent) {
    if (event.key !== 'Escape' || event.defaultPrevented || quitOpen || discardOpen) return;
    event.preventDefault();
    requestClose();
  }

  onMount(() => {
    void tick().then(() => document.getElementById('window-title')?.focus());
    void load(false, true);
    sourcePoll = setInterval(() => {
      if (pendingSourceId || phase !== 'ready') return;
      void bridge
        .listSources()
        .then((next) => {
          sources = next;
        })
        .catch(() => {
          // The supervisor will recover on the next poll; keep the last view.
        });
    }, 3000);
  });

  onDestroy(() => {
    stopEnrollmentPolling();
    if (sourcePoll !== null) clearInterval(sourcePoll);
  });
</script>

<svelte:window onkeydown={onKeydown} />

<main class="hub-window" aria-labelledby="window-title" data-phase={phase}>
  <WindowHeader
    eyebrow="Settings"
    title="WhaleRein Hub"
    subtitle="Control your agents from another device."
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
      <Button variant="secondary" onclick={requestClose}>Close window</Button>
      <Button variant="ghost" onclick={requestQuit}>Quit WhaleRein Hub</Button>
    </div>
  {:else if status}
    <Card class="remote-card">
      <p class="section-eyebrow">Remote access</p>
      <div class="remote-summary">
        <div class="remote-copy" aria-live="polite">
          <p class="remote-state" data-state={connectionState}>
            {remoteAccessLabel(connectionState)}
          </p>
          <p class="remote-detail">{connectionDetail}</p>
        </div>
        {#if connectionState === 'on'}
          <Button variant="ghost" size="sm" onclick={openConnectionSettings}>Change</Button>
        {:else if connectionState === 'off'}
          <Button variant="secondary" size="sm" onclick={openConnectionSettings}>
            Choose connection
          </Button>
        {:else if connectionState === 'error'}
          <Button variant="secondary" size="sm" onclick={openConnectionSettings}>
            Connection settings
          </Button>
        {/if}
      </div>

      {#if connectionState === 'setup'}
        <div class="remote-actions">
          {#if settings}
            <Button
              variant="primary"
              loading={enrollmentPhase === 'starting'}
              loadingLabel="Starting…"
              disabled={enrollmentPhase === 'starting' || enrollmentPhase === 'waiting'}
              onclick={connectCloud}
            >
              Turn on remote access
            </Button>
            {#if enrollmentUrl}
              <Button variant="secondary" size="sm" onclick={openApprovalPage}>
                Open approval page
              </Button>
            {/if}
          {:else}
            <Button variant="secondary" size="sm" onclick={() => load(true, true)}>
              Try again
            </Button>
          {/if}
          <Button variant="secondary" size="sm" onclick={openConnectionSettings}>
            Choose another connection
          </Button>
        </div>

        {#if !settings}
          <Notice tone="warning" live>
            {settingsError
              ? withNextAction(settingsError, 'Try again in a moment.')
              : 'Cloud setup is unavailable right now. Try again in a moment.'}
          </Notice>
        {/if}

        {#if enrollmentPhase === 'starting'}
          <Notice loading live>Starting remote access…</Notice>
        {:else if enrollmentPhase === 'waiting'}
          <Notice tone="info" loading live title="Waiting for browser approval">
            Finish the approval in your browser. This window updates automatically.
          </Notice>
        {:else if enrollmentPhase === 'error'}
          <Notice tone="danger" live>{enrollmentError}</Notice>
        {/if}
      {/if}

      {#if connectionState === 'restart'}
        <div class="remote-actions">
          <Button
            variant={dirty ? 'secondary' : 'primary'}
            loading={applying}
            loadingLabel="Restarting…"
            disabled={applying}
            onclick={requestRestart}
          >
            Restart WhaleRein Hub
          </Button>
        </div>
      {/if}
    </Card>

    <Card class="agents-card">
      <h2 class="card-heading">Agents</h2>
      <p class="card-sub">Turn on remote control for the agents this Mac can run.</p>

      <div class="agents-toolbar">
        <Badge tone="neutral">{countLabel}</Badge>
        <div class="agents-toolbar-actions">
          <label class="inactive-toggle">
            <Switch
              checked={showInactive}
              onCheckedChange={(checked) => (showInactive = checked)}
              aria-label={inactiveLabel}
            />
            <span>{inactiveLabel}</span>
          </label>
          <Button
            variant="secondary"
            size="sm"
            loading={refreshing}
            loadingLabel="Refreshing…"
            onclick={addOrRefresh}
          >
            Refresh agents
          </Button>
        </div>
      </div>

      {#if sources.length === 0 || visibleSources.length === 0}
        <div class="empty-state">
          <p class="empty-title">
            {sources.length === 0 ? 'No agents yet' : 'No active agents'}
          </p>
          <p>Open DSH or Codex, then Refresh agents.</p>
          {#if !showInactive && hiddenCount > 0}
            <p class="empty-hint">
              {sources.length === 1
                ? 'This agent is inactive. Show inactive agents to review it.'
                : `All ${sources.length} agents are inactive. Show inactive agents to review them.`}
            </p>
          {/if}
        </div>
      {:else}
        <ul class="agent-list">
          {#each visibleSources as source (source.id)}
            <SourceRow
              {source}
              pending={pendingSourceId === source.id}
              busy={pendingSourceId !== null}
              error={sourceErrors[source.id] ?? ''}
              onToggle={toggleSource}
            />
          {/each}
        </ul>
      {/if}

      {#if !showInactive && visibleSources.length > 0 && hiddenRemoteCount > 0}
        <p class="agent-footnote">
          {hiddenRemoteCount === 1
            ? 'One inactive agent still has remote control on.'
            : `${hiddenRemoteCount} inactive agents still have remote control on.`}
          Show inactive agents to review.
        </p>
      {/if}
    </Card>

    <Card class="devices-card">
      <h2 class="card-heading">Devices</h2>
      {#if configuredMode === 'cloud' && !enrolled}
        <!-- Pairing is standalone-only in this Hub build, so Cloud keeps the explanation only. -->
        <p class="card-sub">Finish remote access setup before devices can connect.</p>
      {:else if configuredMode === 'cloud' && connectionState === 'restart'}
        <p class="card-sub">Devices can connect after WhaleRein Hub restarts.</p>
      {:else if configuredMode === 'cloud'}
        <p class="card-sub">Devices can use your WhaleRein Cloud account.</p>
      {:else if configuredMode === 'standalone'}
        <p class="card-sub">
          Pair a phone or another computer to control the agents running on this Mac.
        </p>
        <div class="card-actions">
          <Button variant="secondary" size="sm" onclick={openPairing}>Pair a device</Button>
        </div>
      {:else}
        <p class="card-sub">Choose a connection in Advanced before pairing a device.</p>
      {/if}
    </Card>

    <Card class="advanced-card">
      <details bind:open={advancedOpen}>
        <summary class="advanced-summary">
          Advanced{#if dirty}{' '}<span class="advanced-unsaved">· Unsaved changes</span>{/if}
        </summary>
        <div class="advanced-body">
          <section
            class="advanced-section"
            id="connection-settings"
            tabindex="-1"
            bind:this={connectionSection}
            aria-labelledby="connection-heading"
          >
            <h3 id="connection-heading">Connection</h3>
            {#if settings}
              <p class="advanced-hint">Currently using {serviceModeLabel(mode)}.</p>
              <div class="mode-field">
                <span class="field-label" id="connection-mode-label">Connection mode</span>
                <RadioGroup
                  bind:value={draftMode}
                  options={MODE_OPTIONS}
                  label="Connection mode"
                  name="connection-mode"
                />
              </div>

              {#if draftMode === 'cloud'}
                <div class="mode-field">
                  <span class="field-label" id="cloud-environment-label">Cloud environment</span>
                  <Select
                    bind:value={draftEnvironment}
                    options={ENVIRONMENT_OPTIONS}
                    label="Cloud environment"
                    id="cloud-environment"
                  />
                </div>
              {/if}

              {#if dirty || restartNeeded}
                <!-- One primary per state: setup owns the primary slot while it is visible. -->
                <div class="card-actions">
                  <Button
                    variant={connectionState === 'setup' ||
                    (connectionState === 'restart' && !dirty)
                      ? 'secondary'
                      : 'primary'}
                    size="sm"
                    loading={applying}
                    loadingLabel="Applying…"
                    disabled={applying}
                    onclick={applyAndRestart}
                  >
                    Apply & Restart
                  </Button>
                  {#if dirty}
                    <Button variant="secondary" size="sm" onclick={discardChanges}>Discard</Button>
                  {/if}
                </div>
              {/if}

              {#if settings.error}
                <Notice tone="warning" live>{withNextAction(settings.error, 'Try again.')}</Notice>
              {/if}
              {#if applyError}
                <Notice tone="danger" live>{applyError}</Notice>
              {/if}
            {:else}
              <Notice tone="warning" title="Connection settings are unavailable" live>
                <p>
                  {settingsError
                    ? withNextAction(settingsError, 'Try again.')
                    : 'The local service did not report its connection settings. Try again.'}
                </p>
                <div class="state-actions">
                  <Button variant="secondary" size="sm" onclick={() => load(true, true)}>
                    Try again
                  </Button>
                </div>
              </Notice>
            {/if}
          </section>

          <section class="advanced-section" aria-labelledby="host-heading">
            <h3 id="host-heading">Host</h3>
            <div class="fact-grid">
              <div class="fact">
                <span class="fact-label">Host ID</span>
                <span class="fact-value">{status?.authorityLabel ?? 'Not reported'}</span>
              </div>
              <div class="fact">
                <span class="fact-label">Protocol</span>
                <span class="fact-value">{status?.protocolVersion ?? 0}</span>
              </div>
              <div class="fact">
                <span class="fact-label">Version</span>
                <span class="fact-value">WhaleRein Hub {status?.version ?? 'unknown'}</span>
              </div>
              <div class="fact">
                <span class="fact-label">Connection</span>
                <span class="fact-value inline">
                  <Badge tone={remoteAccessTone(connectionState)}>
                    {remoteAccessLabel(connectionState)}
                  </Badge>
                </span>
              </div>
            </div>
          </section>

          <section class="advanced-section" aria-labelledby="recovery-heading">
            <h3 id="recovery-heading">Recovery</h3>
            <p class="privacy-note">
              If this Hub lost its Cloud credential, approve a recovery in the browser. The
              recovered credential is written for the next start.
            </p>
            <div class="form-actions">
              <Button
                variant="secondary"
                size="sm"
                loading={recovering}
                loadingLabel="Starting…"
                disabled={recovering}
                onclick={recoverCredential}
              >
                Recover Cloud credential
              </Button>
              {#if recovery?.approvalUrl}
                <Button variant="ghost" size="sm" onclick={openRecoveryApproval}>
                  Open approval page
                </Button>
              {/if}
              {#if recovery}
                <Badge
                  tone={recovery.status === 'recovered'
                    ? 'success'
                    : recovery.status === 'failed'
                      ? 'danger'
                      : 'neutral'}
                >
                  {recovery.status}
                </Badge>
              {/if}
            </div>
            {#if recovery?.error}
              <Notice tone="danger" live>{withNextAction(recovery.error, 'Try again.')}</Notice>
            {/if}
          </section>
        </div>
      </details>
    </Card>

    <footer class="window-footer">
      <div class="footer-secondary">
        <Button variant="ghost" size="sm" onclick={requestClose}>Close window</Button>
        <Button
          variant="ghost"
          size="sm"
          loading={applying}
          loadingLabel="Restarting…"
          disabled={applying}
          onclick={requestRestart}
        >
          Restart Hub
        </Button>
        <Button variant="ghost" size="sm" onclick={requestQuit}>Quit WhaleRein Hub</Button>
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

<AlertDialog
  bind:open={discardOpen}
  title="Discard unsaved changes?"
  description="Your connection choice has not been applied yet."
  confirmLabel="Discard changes"
  cancelLabel="Keep editing"
  onConfirm={discardAndContinue}
  onOpenChange={(open) => {
    if (!open) pendingAction = null;
  }}
/>
