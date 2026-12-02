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
    safeText,
    type CloudEnvironment,
    type CloudRecovery,
    type HubStatus,
    type ServiceMode,
    type ServiceSettings,
    type Source
  } from '../lib/bridge';
  import { environmentLabel, isVisibleByDefault, serviceModeLabel } from '../lib/format';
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
  const ENROLLMENT_DELAYS = [1000, 2000, 3000, 5000, 8000];

  let phase = $state<'loading' | 'ready' | 'error'>('loading');
  let status = $state<HubStatus | null>(null);
  let settings = $state<ServiceSettings | null>(null);
  let settingsError = $state('');
  let sources = $state<Source[]>([]);
  let errorText = $state('');
  let checking = $state(false);
  let refreshing = $state(false);
  let attaching = $state<string | null>(null);
  let installing = $state<string | null>(null);
  let quitOpen = $state(false);
  let quitting = $state(false);
  let quitError = $state<string | undefined>(undefined);
  let recovery = $state<CloudRecovery | null>(null);
  let recovering = $state(false);

  let draftMode = $state<string>('standalone');
  let draftEnvironment = $state<string>('local');
  let applyingMode = $state(false);
  let changeApplied = $state(false);
  let restarting = $state(false);
  let restartError = $state('');
  let showInactive = $state(false);

  let enrollmentPhase = $state<EnrollmentPhase>('idle');
  let enrollmentUrl = $state('');
  let enrollmentError = $state('');
  let enrollmentPolling = false;
  let enrollmentTimer: ReturnType<typeof setTimeout> | null = null;
  let enrollmentAttempt = 0;

  const mode = $derived(settings?.mode ?? status?.mode ?? null);
  const savedMode = $derived(settings ? configuredModeChoice(settings) : mode);
  const enrolled = $derived(settings?.enrolled ?? status?.enrolled ?? false);
  const modeLabel = $derived(serviceModeLabel(mode));
  const configuredModeLabel = $derived.by(() => {
    const raw = settings?.configuredMode ?? '';
    if (raw === 'cloud' || raw === 'standalone') return serviceModeLabel(raw);
    return safeText(raw, 48) || 'Not reported';
  });
  const configuredEnvironment = $derived(settings?.cloudEnvironment ?? 'local');
  const restartNeeded = $derived(Boolean(settings?.restartRequired) || changeApplied);
  const authorityLabel = $derived(status?.authorityLabel ?? 'Not reported');

  const visibleSources = $derived.by(() => {
    const list = showInactive ? [...sources] : sources.filter(isVisibleByDefault);
    return list.sort((left, right) => Number(right.live) - Number(left.live));
  });
  const liveCount = $derived(sources.filter((source) => source.live).length);
  const hiddenInactiveCount = $derived(
    sources.filter((source) => !isVisibleByDefault(source)).length
  );
  const allOffline = $derived(sources.length > 0 && liveCount === 0);

  const connectionLabel = $derived.by(() => {
    if (!status) return 'Unknown';
    if (!enrolled) return 'Not paired';
    if (liveCount > 0) return 'Connected';
    return 'Waiting for agents';
  });
  const serviceDescription = $derived.by(() => {
    if (mode === 'cloud')
      return 'Signed in through WhaleRein Cloud. Eligible devices open this Hub without pairing.';
    if (mode === 'standalone') return 'Paired devices are approved once from this computer.';
    return 'Choose Standalone or Cloud below, then restart this Hub.';
  });
  const enrollmentBadgeTone = $derived(
    enrolled || enrollmentPhase === 'approved'
      ? 'success'
      : enrollmentPhase === 'error'
        ? 'danger'
        : 'warning'
  );

  function configuredModeChoice(value: ServiceSettings): ServiceMode {
    if (value.configuredMode === 'cloud' || value.configuredMode === 'standalone')
      return value.configuredMode;
    return value.mode;
  }

  function syncDraft(next: ServiceSettings) {
    draftMode = configuredModeChoice(next);
    draftEnvironment = next.cloudEnvironment;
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

  async function refreshStatus() {
    if (checking) return;
    checking = true;
    try {
      status = await bridge.status();
      try {
        settings = await bridge.serviceSettings();
        settingsError = '';
      } catch (error) {
        settingsError = safeDetail(error);
      }
      toast.success('Service status refreshed');
    } catch (error) {
      toast.error('Service status is unavailable', { description: safeDetail(error) });
    } finally {
      checking = false;
    }
  }

  async function applyMode() {
    if (applyingMode || !settings) return;
    applyingMode = true;
    restartError = '';
    const persistedMode = configuredModeChoice(settings);
    const changed =
      draftMode !== persistedMode ||
      (draftMode === 'cloud' && draftEnvironment !== settings.cloudEnvironment);
    try {
      const next = await bridge.setServiceMode(
        draftMode as ServiceMode,
        draftEnvironment as CloudEnvironment
      );
      settings = next;
      changeApplied = changed;
      toast.success('Service mode saved', {
        description: 'Restart WhaleRein Hub to apply the saved choice.'
      });
    } catch (error) {
      toast.error('Service mode could not be saved', { description: safeDetail(error) });
    } finally {
      applyingMode = false;
    }
  }

  async function restartHub() {
    if (restarting) return;
    restarting = true;
    restartError = '';
    try {
      await bridge.restartHub();
      changeApplied = false;
      toast.success('WhaleRein Hub is restarting');
      await load(true, true);
    } catch (error) {
      restartError = safeDetail(error);
      toast.error('WhaleRein Hub could not restart', { description: restartError });
    } finally {
      restarting = false;
    }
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
    if (settings) settings = { ...settings, enrolled: true };
    toast.success('Cloud connected');
    try {
      settings = { ...(await bridge.serviceSettings()), enrolled: true };
      settingsError = '';
    } catch {
      // The approved state stays visible even if the follow-up read fails.
    }
  }

  function scheduleEnrollmentPoll() {
    if (enrollmentAttempt >= ENROLLMENT_DELAYS.length) {
      enrollmentPhase = 'error';
      enrollmentError =
        'Cloud approval is still pending. Open the approval page, then try Connect Cloud again.';
      return;
    }
    const delay = ENROLLMENT_DELAYS[enrollmentAttempt++];
    enrollmentTimer = setTimeout(() => {
      enrollmentTimer = null;
      void pollEnrollment();
    }, delay);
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
        enrollmentError = safeText(result.error, 200);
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
        enrollmentError = 'Cloud enrollment did not complete. Try again from this window.';
        stopEnrollmentPolling();
        return;
      }
      enrollmentPhase = 'waiting';
      scheduleEnrollmentPoll();
    } catch (error) {
      enrollmentPhase = 'error';
      enrollmentError = safeDetail(error);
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
        enrollmentError = safeText(started.error, 200);
        return;
      }
      const state = normalizeEnrollmentState(started.state);
      if (state === 'approved') {
        await markEnrolled();
        return;
      }
      if (state === 'error') {
        enrollmentPhase = 'error';
        enrollmentError = 'Cloud enrollment was rejected. Contact your Cloud administrator.';
        return;
      }
      enrollmentPhase = 'waiting';
      scheduleEnrollmentPoll();
    } catch (error) {
      enrollmentPhase = 'error';
      enrollmentError = safeDetail(error);
    }
  }

  async function openApprovalPage() {
    if (!enrollmentUrl) return;
    try {
      await bridge.openExternalUrl(enrollmentUrl);
    } catch (error) {
      toast.error('The approval page could not open', { description: safeDetail(error) });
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
          : 'Start DSH Web or Codex, then add or refresh sources again.'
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

  async function installPlugin(source: Source) {
    if (installing || !source.profile) return;
    installing = source.registration;
    try {
      const result = await bridge.installDshPlugin(source.profile);
      if (result.state === 'unsupported') {
        toast.error('The DSH plugin could not be installed', {
          description: result.detail ?? 'This DSH profile is not supported.'
        });
      } else {
        toast.success('DSH plugin installed', {
          description:
            result.detail ?? 'Restart this DSH profile, then add or refresh sources.'
        });
      }
      try {
        sources = await bridge.listSources();
      } catch {
        // Keep the previous projection until the next refresh.
      }
    } catch (error) {
      toast.error('The DSH plugin could not be installed', { description: safeDetail(error) });
    } finally {
      installing = null;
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
    void load(false, true);
  });

  onDestroy(stopEnrollmentPolling);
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
    <Card
      title="Service mode"
      description="Choose where WhaleRein Hub routes agent access. A restart applies the saved choice."
    >
      {#if settings}
        <div class="mode-field">
          <span class="field-label" id="service-mode-label">Service mode</span>
          <RadioGroup
            bind:value={draftMode}
            options={MODE_OPTIONS}
            label="Service mode"
            name="service-mode"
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

        <div class="fact-grid mode-facts">
          <div class="fact">
            <span class="fact-label">Active mode</span>
            <span class="fact-value">{modeLabel}</span>
          </div>
          <div class="fact">
            <span class="fact-label">Configured</span>
            <span class="fact-value">{configuredModeLabel}</span>
          </div>
          {#if draftMode === 'cloud' || settings?.configuredMode === 'cloud'}
            <div class="fact">
              <span class="fact-label">Cloud environment</span>
              <span class="fact-value">{environmentLabel(configuredEnvironment)}</span>
            </div>
            <div class="fact">
              <span class="fact-label">Enrollment</span>
              <span class="fact-value inline">
                <Badge tone={enrollmentBadgeTone}>
                  {enrolled || enrollmentPhase === 'approved'
                    ? 'Enrolled'
                    : enrollmentPhase === 'waiting' || enrollmentPhase === 'starting'
                      ? 'Approval pending'
                      : 'Not enrolled'}
                </Badge>
              </span>
            </div>
          {/if}
        </div>

        <div class="card-actions">
          <Button
            size="sm"
            loading={applyingMode}
            loadingLabel="Applying…"
            disabled={applyingMode}
            onclick={applyMode}
          >
            Apply
          </Button>
        </div>

        {#if restartNeeded}
          <Notice tone="warning" title="Restart WhaleRein Hub to apply" live>
            <p>The saved service mode takes effect after WhaleRein Hub restarts.</p>
          </Notice>
          <div class="card-actions">
            <Button
              variant="secondary"
              size="sm"
              loading={restarting}
              loadingLabel="Restarting…"
              disabled={restarting}
              onclick={restartHub}
            >
              Restart WhaleRein Hub
            </Button>
          </div>
        {/if}

        {#if restartError}
          <Notice tone="danger" live>{restartError}</Notice>
        {/if}

        {#if settings.error}
          <Notice tone="danger" live>{settings.error}</Notice>
        {/if}

        {#if savedMode === 'cloud'}
          <div class="enrollment">
            {#if enrolled || enrollmentPhase === 'approved'}
              <Notice tone="success" live>Cloud enrollment is approved.</Notice>
            {:else}
              <p class="privacy-note">
                Cloud mode needs one browser approval for this computer. Nothing is shared until the
                approval completes.
              </p>
              <div class="form-actions">
                <Button
                  variant="secondary"
                  size="sm"
                  loading={enrollmentPhase === 'starting'}
                  loadingLabel="Starting…"
                  disabled={enrollmentPhase === 'starting' || enrollmentPhase === 'waiting'}
                  onclick={connectCloud}
                >
                  Connect Cloud
                </Button>
                {#if enrollmentUrl}
                  <Button variant="secondary" size="sm" onclick={openApprovalPage}>
                    Open approval page
                  </Button>
                {/if}
              </div>
              {#if enrollmentPhase === 'starting'}
                <Notice loading live>Starting Cloud enrollment…</Notice>
              {:else if enrollmentPhase === 'waiting'}
                <Notice tone="info" live>Waiting for Cloud approval…</Notice>
              {:else if enrollmentPhase === 'error'}
                <Notice tone="danger" live>{enrollmentError}</Notice>
              {/if}
            {/if}
          </div>
        {/if}
      {:else}
        <Notice tone="warning" title="Service mode is unavailable" live>
          <p>{settingsError || 'The local service did not report its service settings.'}</p>
          <div class="state-actions">
            <Button variant="secondary" size="sm" onclick={() => load(true, true)}>
              Try again
            </Button>
          </div>
        </Notice>
      {/if}
    </Card>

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
              <Badge tone={enrolled ? 'success' : 'warning'}>
                {enrolled ? 'Enrolled' : 'Not enrolled'}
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
              <Badge tone={enrolled ? (liveCount > 0 ? 'success' : 'warning') : 'neutral'}>
                {connectionLabel}
              </Badge>
            </span>
          </div>
        {:else}
          <div class="fact">
            <span class="fact-label">Configuration</span>
            <span class="fact-value">Choose a service above</span>
          </div>
        {/if}
        <div class="fact">
          <span class="fact-label">Version</span>
          <span class="fact-value">
            WhaleRein Hub {status.version} · Protocol {status.protocolVersion}
          </span>
        </div>
      </div>

      {#if mode === 'cloud' && !authorityLabel}
        <Notice tone="warning" title="Not signed in">
          Sign in to WhaleRein Cloud from the tray. This window updates after the service is ready.
        </Notice>
      {:else if mode === null}
        <Notice tone="info" title="No service configured">
          Choose Standalone or Cloud above, then restart this Hub. This window updates when the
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
        <div class="source-toolbar-actions">
          <label class="inactive-toggle">
            <Switch
              checked={showInactive}
              onCheckedChange={(checked) => (showInactive = checked)}
              aria-label="Show inactive sources"
            />
            <span>Show inactive</span>
          </label>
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
      </div>

      {#if allOffline}
        <Notice tone="warning" title="All discovered agents are offline">
          Last known identities stay listed. Start the agent or check its connection, then add or
          refresh sources.
        </Notice>
      {/if}

      {#if visibleSources.length === 0}
        <div class="empty-state">
          <p class="empty-title">
            {sources.length === 0 ? 'No supported agents discovered' : 'No live sources yet'}
          </p>
          <p>Start DSH Web or Codex, then Add or refresh sources.</p>
          <p>WhaleRein Hub never installs agent products.</p>
          {#if !showInactive && hiddenInactiveCount > 0}
            <p class="empty-hint">
              Show inactive to review
              {hiddenInactiveCount}
              installed {hiddenInactiveCount === 1 ? 'source' : 'sources'} that
              {hiddenInactiveCount === 1 ? 'is' : 'are'} offline.
            </p>
          {/if}
        </div>
      {:else}
        <ul class="source-list">
          {#each visibleSources as source, index (source.registration)}
            <SourceRow
              {source}
              {index}
              attaching={attaching === source.registration}
              installing={installing === source.registration}
              onToggle={toggleSharing}
              onAttach={attach}
              onInstall={installPlugin}
            />
          {/each}
        </ul>
      {/if}
    </Card>

    <Card>
      <h2>Cloud credential recovery</h2>
      <p class="privacy-note">
        If this Hub lost its Cloud broker credential, approve a recovery in the browser. The
        recovered credential is written for the next start.
      </p>
      <div class="footer-secondary">
        <Button variant="secondary" size="sm" disabled={recovering} onclick={recoverCredential}>
          {recovering ? 'Starting…' : 'Recover Cloud credential'}
        </Button>
        {#if recovery?.approvalUrl}
          <a href={recovery.approvalUrl} target="_blank" rel="noreferrer">Open approval page</a>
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
      {#if recovery?.error}<Notice tone="danger">{recovery.error}</Notice>{/if}
    </Card>

    <footer class="window-footer">
      <div class="footer-secondary">
        <Button variant="ghost" size="sm" onclick={closeWindow}>Close window</Button>
        <Button variant="ghost" size="sm" loading={restarting} loadingLabel="Restarting…" disabled={restarting} onclick={restartHub}>
          Restart Hub
        </Button>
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
