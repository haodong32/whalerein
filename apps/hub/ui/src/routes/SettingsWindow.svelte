<script lang="ts">
  import { onDestroy, onMount, tick } from 'svelte';
  import {
    AlertDialog,
    Badge,
    Button,
    Card,
    Dialog,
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
    type CodexClient,
    type CodexConnection,
    type DiagnosticsEndpoint,
    type OwnerSnapshot,
    type RuntimeSnapshot,
    type ServiceMode,
    type ServiceSettings,
    type SourceControl
  } from '../lib/bridge';
  import {
    activeWatchCount,
    cloudStatusLabel,
    cloudStatusTone,
    environmentLabel,
    errorLayerLabel,
    formatErrorTime,
    formatUptime,
    isAgentActive,
    mergeAgents,
    openChannelCount,
    plainDetail,
    remoteAccessLabel,
    remoteAccessState,
    remoteAccessTone,
    serviceModeLabel,
    snapshotUptimeSeconds,
    withNextAction,
    type Agent
  } from '../lib/format';
  import OwnerConnections from '../components/OwnerConnections.svelte';
  import PairingRequests from '../components/PairingRequests.svelte';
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
  let snapshot = $state<RuntimeSnapshot | null>(null);
  let owner = $state<OwnerSnapshot | null>(null);
  let controls = $state<SourceControl[]>([]);
  let settings = $state<ServiceSettings | null>(null);
  let settingsError = $state('');
  let errorText = $state('');
  let refreshing = $state(false);
  let pendingSourceId = $state<string | null>(null);
  let codexSetup = $state<{
    id: string;
    plan: Extract<CodexConnection, { state: 'setup' }>;
  } | null>(null);
  let codexSetupOpen = $state(false);
  let codexWaiting = $state(false);
  let codexRestartError = $state('');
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

  let diagnostics = $state<DiagnosticsEndpoint | null>(null);
  let diagnosticsLoading = $state(false);
  let diagnosticsError = $state('');
  let endpointCopied = $state(false);
  let copiedTimer: ReturnType<typeof setTimeout> | null = null;

  let enrollmentPhase = $state<EnrollmentPhase>('idle');
  let enrollmentUrl = $state('');
  let enrollmentError = $state('');
  let enrollmentPolling = false;
  let enrollmentTimer: ReturnType<typeof setTimeout> | null = null;
  let enrollmentAttempt = 0;
  let sourcePoll: ReturnType<typeof setInterval> | null = null;
  let runtimeRevision = 0;
  // Every poll gets its own generation; a slow older response is discarded even
  // when no user action changed the runtime revision in the meantime.
  let sourcePollGeneration = 0;
  let appliedSourcePoll = 0;
  let ownerGeneration = 0;
  let appliedOwnerPoll = 0;
  let destroyed = false;

  const agents = $derived(
    mergeAgents(snapshot, controls).map((agent) => ({
      ...agent,
      clients:
        owner?.clients.filter((client) =>
          client.agents.some((entry) => entry.agentId === agent.agentId)
        ).length ?? agent.clients
    }))
  );
  const cloudState = $derived(snapshot?.cloud.state ?? 'disabled');
  const cloudError = $derived(snapshot?.cloud.lastError ?? null);
  const recentErrors = $derived(snapshot?.recentErrors ?? []);
  const uptimeLabel = $derived(formatUptime(snapshotUptimeSeconds(snapshot)));
  const configuredMode = $derived.by((): ServiceMode | null => {
    const raw = settings?.configuredMode;
    if (raw === 'cloud' || raw === 'standalone') return raw;
    return null;
  });
  // Without a saved selection the runtime is not offering a connection yet.
  const mode = $derived(configuredMode === null ? null : (settings?.mode ?? null));
  const savedMode = $derived((configuredMode ?? settings?.mode ?? 'standalone') as ServiceMode);
  const enrolled = $derived(settings?.enrolled ?? cloudState === 'ready');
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
    remoteAccessState(cloudState, configuredMode, enrolled, restartNeeded)
  );
  // `last_error` can survive a successful reconnect. Only a live failure state
  // may render the failure notice, so a recovered link never looks stopped.
  const cloudFailure = $derived(
    connectionState === 'error' || connectionState === 'degraded' ? cloudError : null
  );

  const connectionDetail = $derived.by(() => {
    if (connectionState === 'error')
      return cloudError?.message
        ? plainDetail(cloudError.message)
        : 'The local service stopped. Restart WhaleRein Hub from the footer, then try again.';
    if (connectionState === 'connecting') return 'Connecting to WhaleRein Cloud…';
    if (connectionState === 'degraded')
      return 'The Cloud connection is degraded. Devices may be unable to connect right now.';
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

  const activeAgents = $derived(agents.filter((agent) => isAgentActive(agent) || agent.readOnly));
  const inactiveAgents = $derived(
    agents.filter((agent) => !isAgentActive(agent) && !agent.readOnly)
  );
  const visibleAgents = $derived(
    showInactive ? [...activeAgents, ...inactiveAgents] : activeAgents
  );
  const hiddenCount = $derived(inactiveAgents.length);
  const countLabel = $derived.by(() => {
    const total = agents.length;
    const unit = total === 1 ? 'agent' : 'agents';
    if (visibleAgents.length === total) return `${total} ${unit}`;
    return `${visibleAgents.length} of ${total} ${unit}`;
  });
  const inactiveLabel = $derived(
    hiddenCount > 0 ? `Show inactive agents (${hiddenCount})` : 'Show inactive agents'
  );
  const hiddenRemoteCount = $derived(inactiveAgents.filter((agent) => agent.remoteEnabled).length);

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

  async function refreshOwner() {
    const generation = ++ownerGeneration;
    const nextOwner = await bridge.ownerSnapshot();
    applyOwner(nextOwner, generation);
  }

  async function load(quiet = false, syncDraftFromSettings = false) {
    runtimeRevision += 1;
    sourcePollGeneration += 1;
    if (!quiet) phase = 'loading';
    try {
      const ownerRequest = ++ownerGeneration;
      const [nextSnapshot, nextControls, settingsResult, nextOwner] = await Promise.all([
        bridge.runtimeSnapshot(),
        bridge.listSources().catch(() => null),
        bridge
          .serviceSettings()
          .then((value) => ({ ok: true as const, value }))
          .catch((error: unknown) => ({ ok: false as const, error })),
        bridge.ownerSnapshot().catch(() => null)
      ]);
      snapshot = nextSnapshot;
      if (nextOwner) applyOwner(nextOwner, ownerRequest);
      if (nextControls) controls = nextControls;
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
    if (refreshing || pendingSourceId !== null) return;
    const revision = (runtimeRevision += 1);
    sourcePollGeneration += 1;
    refreshing = true;
    try {
      const [nextSnapshot, nextControls] = await Promise.all([
        bridge.runtimeSnapshot(),
        bridge.listSources()
      ]);
      // A toggle that finished while this refresh was in flight is newer than
      // the response captured here, so the refresh must not apply it.
      if (revision !== runtimeRevision) return;
      snapshot = nextSnapshot;
      controls = nextControls;
      sourceErrors = {};
      errorText = '';
      phase = 'ready';
      toast.success(agents.length ? 'Agents refreshed' : 'No agents found', {
        description: agents.length
          ? 'Supported agents on this Mac are listed.'
          : 'Open DSH or Codex, then try again.'
      });
    } catch (error) {
      if (revision === runtimeRevision)
        toast.error('Agents could not be refreshed', { description: friendlyError(error) });
    } finally {
      refreshing = false;
    }
  }

  async function applyAppServer(agent: Agent) {
    if (pendingSourceId !== null) return;
    runtimeRevision += 1;
    pendingSourceId = agent.id;
    try {
      const result = await bridge.applyDshAppServer(agent.id);
      controls = result.sources;
      toast.success('DSH App Server set up', {
        description: result.restartRequired
          ? 'Quit and reopen this DSH profile to finish setup.'
          : 'Open this DSH profile to connect it.'
      });
    } catch (error) {
      toast.error('Could not set up DSH App Server', { description: friendlyError(error) });
    } finally {
      pendingSourceId = null;
      refreshLiveViews();
    }
  }

  async function connectCodex(id: string) {
    if (pendingSourceId !== null) return;
    runtimeRevision += 1;
    sourcePollGeneration += 1;
    pendingSourceId = id;
    try {
      const result = await bridge.connectCodex(id);
      if (result.state === 'connected') {
        controls = result.sources;
        codexSetup = null;
        codexSetupOpen = false;
        codexWaiting = false;
        toast.success('Codex connected and sharing');
      } else {
        codexSetup = { id, plan: result };
        if (!codexWaiting) {
          codexRestartError = '';
          codexSetupOpen = true;
        }
      }
    } catch (error) {
      codexSetup = null;
      codexSetupOpen = false;
      codexWaiting = false;
      toast.error('Codex could not connect', { description: friendlyError(error) });
    } finally {
      pendingSourceId = null;
    }
  }

  function cancelCodexSetup() {
    codexSetup = null;
    codexSetupOpen = false;
    codexWaiting = false;
  }

  async function confirmCodexRestart(client: CodexClient) {
    const setup = codexSetup;
    if (!setup || pendingSourceId !== null) return;
    runtimeRevision += 1;
    sourcePollGeneration += 1;
    pendingSourceId = setup.id;
    codexRestartError = '';
    try {
      await bridge.restartCodexClient(setup.id, client);
      if (codexSetup?.id === setup.id) {
        codexWaiting = true;
        codexSetupOpen = false;
      }
    } catch (error) {
      codexRestartError = safeDetail(error);
    } finally {
      pendingSourceId = null;
      refreshLiveViews();
    }
  }

  async function copyCodexCommand(command: string) {
    try {
      await navigator.clipboard.writeText(command);
      toast.success('Command copied');
    } catch {
      toast.error('Could not copy the command');
    }
  }

  async function toggleSource(target: Agent, enabled: boolean) {
    if (pendingSourceId) return;
    if (!enabled && codexSetup?.id === target.id) cancelCodexSetup();
    // Resolve the current row: a queued switch event can carry a stale prop.
    const agent = agents.find((item) => item.id === target.id) ?? target;
    const hadFocus =
      document.activeElement instanceof HTMLElement &&
      document.activeElement.closest('li.agent')?.getAttribute('data-agent-id') === agent.id;
    runtimeRevision += 1;
    sourcePollGeneration += 1;
    const previousRemote = agent.remoteEnabled;
    let currentId = agent.id;
    pendingSourceId = agent.id;
    sourceErrors = { ...sourceErrors, [agent.id]: '' };
    controls = controls.map((control) =>
      control.id === agent.id ? { ...control, remoteEnabled: enabled } : control
    );
    try {
      const next = await bridge.setSourceRemoteEnabled(agent.id, enabled);
      controls = next;
      sourceErrors = {};
      // The first enable moves a discovered registration key to its public id.
      // Match by product and label so the rest of the update follows the row.
      const updated =
        next.find((item) => item.id === agent.id) ??
        next.find((item) => item.product === agent.product && item.label === agent.label);
      if (updated) {
        currentId = updated.id;
        pendingSourceId = updated.id;
      }
      try {
        snapshot = await bridge.runtimeSnapshot();
      } catch (error) {
        sourceErrors = { ...sourceErrors, [currentId]: friendlyError(error) };
      }
      if (enabled && updated && !updated.remoteEnabled) {
        toast.success('Set up. Restart DSH to finish.', { description: agent.label });
      } else {
        toast.success(
          agent.readOnly
            ? enabled
              ? 'Session sharing on'
              : 'Session sharing off'
            : enabled
              ? 'Remote control on'
              : 'Remote control off',
          {
            description: agent.label
          }
        );
      }
    } catch (error) {
      controls = controls.map((control) =>
        control.id === agent.id ? { ...control, remoteEnabled: previousRemote } : control
      );
      sourceErrors = { ...sourceErrors, [agent.id]: friendlyError(error) };
    } finally {
      pendingSourceId = null;
      // Re-keying the row remounts its switch, so put keyboard focus back on
      // the same control after Svelte has rendered the migrated identity.
      if (hadFocus) {
        await tick();
        const row = Array.from(document.querySelectorAll<HTMLElement>('li.agent')).find(
          (node) => node.dataset.agentId === currentId
        );
        row?.querySelector<HTMLElement>('[role="switch"]')?.focus();
      }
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
      cancelCodexSetup();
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
      cancelCodexSetup();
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

  async function loadDiagnostics() {
    if (diagnosticsLoading) return;
    diagnosticsLoading = true;
    diagnosticsError = '';
    try {
      diagnostics = await bridge.diagnosticsEndpoint();
    } catch (error) {
      diagnosticsError = friendlyError(error);
    } finally {
      diagnosticsLoading = false;
    }
  }

  async function copyEndpoint() {
    const value = diagnostics?.endpoint;
    if (!value) return;
    try {
      await navigator.clipboard.writeText(value);
      endpointCopied = true;
      if (copiedTimer !== null) clearTimeout(copiedTimer);
      copiedTimer = setTimeout(() => {
        endpointCopied = false;
        copiedTimer = null;
      }, 2000);
    } catch {
      toast.error('The diagnostics address could not be copied', {
        description: 'Select it and copy manually.'
      });
    }
  }

  // The endpoint is Advanced-only, so it is not requested until that section opens.
  $effect(() => {
    if (advancedOpen && diagnostics === null && !diagnosticsLoading && !diagnosticsError) {
      void loadDiagnostics();
    }
  });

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
    if (
      event.key !== 'Escape' ||
      event.defaultPrevented ||
      quitOpen ||
      discardOpen ||
      codexSetupOpen
    )
      return;
    event.preventDefault();
    requestClose();
  }

  function applyOwner(nextOwner: typeof owner, generation: number) {
    if (destroyed || generation < appliedOwnerPoll) return;
    appliedOwnerPoll = generation;
    owner = nextOwner;
  }

  function refreshLiveViews() {
    if (phase !== 'ready' || destroyed) return;

    // Device presence keeps updating while Agent discovery or a switch is busy.
    const ownerRequest = ++ownerGeneration;
    void bridge
      .ownerSnapshot()
      .then((nextOwner) => applyOwner(nextOwner, ownerRequest))
      .catch(() => {});

    if (pendingSourceId !== null || refreshing) return;
    const revision = runtimeRevision;
    const generation = ++sourcePollGeneration;
    void Promise.all([bridge.runtimeSnapshot(), bridge.listSources()])
      .then(([nextSnapshot, nextControls]) => {
        if (
          destroyed ||
          generation < appliedSourcePoll ||
          revision !== runtimeRevision ||
          pendingSourceId !== null ||
          refreshing
        )
          return;
        appliedSourcePoll = generation;
        snapshot = nextSnapshot;
        controls = nextControls;
        sourceErrors = {};
        const setup = codexSetup;
        if (
          setup &&
          codexWaiting &&
          nextControls.some(
            (source) =>
              source.id === setup.id && (source.status === 'off' || source.status === 'ready')
          )
        ) {
          void connectCodex(setup.id);
        }
      })
      .catch(() => {});
  }

  onMount(() => {
    void tick().then(() => document.getElementById('window-title')?.focus());
    void load(false, true);
    sourcePoll = setInterval(refreshLiveViews, 1000);
  });

  onDestroy(() => {
    destroyed = true;
    stopEnrollmentPolling();
    if (sourcePoll !== null) clearInterval(sourcePoll);
    if (copiedTimer !== null) clearTimeout(copiedTimer);
  });
</script>

<svelte:window onkeydown={onKeydown} onfocus={refreshLiveViews} />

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
  {:else if snapshot}
    <p class="hub-summary">
      1 Hub · {agents.filter((agent) => agent.agentId !== null && agent.remoteEnabled).length}
      agents · {owner?.clients.length ?? 0} devices connected
    </p>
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
        {:else if connectionState === 'error' || connectionState === 'degraded'}
          <Button variant="secondary" size="sm" onclick={openConnectionSettings}>
            Connection settings
          </Button>
        {/if}
      </div>

      {#if cloudFailure}
        <Notice
          tone={connectionState === 'degraded' ? 'warning' : 'danger'}
          title={connectionState === 'degraded'
            ? 'Cloud connection is degraded'
            : 'Cloud connection stopped'}
          live
        >
          <p>{withNextAction(cloudFailure.message, 'Try again in a moment.')}</p>
          <p class="error-meta">
            {errorLayerLabel(cloudFailure.layer)} · {cloudFailure.code}
            {#if cloudFailure.traceId}· trace {cloudFailure.traceId}{/if}
          </p>
        </Notice>
      {/if}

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
            disabled={pendingSourceId !== null}
            onclick={addOrRefresh}
          >
            Refresh agents
          </Button>
        </div>
      </div>

      {#if agents.length === 0 || visibleAgents.length === 0}
        <div class="empty-state">
          <p class="empty-title">
            {agents.length === 0 ? 'No agents yet' : 'No active agents'}
          </p>
          <p>Open DSH or Codex, then Refresh agents.</p>
          {#if !showInactive && hiddenCount > 0}
            <p class="empty-hint">
              {agents.length === 1
                ? 'This agent is inactive. Show inactive agents to review it.'
                : `All ${agents.length} agents are inactive. Show inactive agents to review them.`}
            </p>
          {/if}
        </div>
      {:else}
        <ul class="agent-list">
          {#each visibleAgents as agent (agent.id)}
            <SourceRow
              {agent}
              pending={pendingSourceId === agent.id}
              busy={pendingSourceId !== null}
              error={sourceErrors[agent.id] ?? ''}
              onToggle={toggleSource}
              onAppServerAction={applyAppServer}
              onConnectCodex={(agent) => void connectCodex(agent.id)}
            />
          {/each}
        </ul>
      {/if}

      {#if codexWaiting && codexSetup}
        <div class="codex-setup" role="status">
          <p>Waiting for the shared Codex App Server.</p>
          <Button size="sm" variant="ghost" onclick={cancelCodexSetup}>Cancel setup</Button>
        </div>
      {/if}

      {#if !showInactive && visibleAgents.length > 0 && hiddenRemoteCount > 0}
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
      {:else if configuredMode === 'cloud' && connectionState === 'connecting'}
        <p class="card-sub">
          Devices can connect once this Mac finishes connecting to WhaleRein Cloud.
        </p>
      {:else if configuredMode === 'cloud' && connectionState === 'restart'}
        <p class="card-sub">Devices can connect after WhaleRein Hub restarts.</p>
      {:else if configuredMode === 'cloud' && connectionState === 'degraded'}
        <p class="card-sub">Devices can connect when the Cloud connection recovers.</p>
      {:else if configuredMode === 'cloud' && connectionState === 'error'}
        <p class="card-sub">Devices cannot connect until the Cloud connection is restored.</p>
      {:else if configuredMode === 'cloud' && connectionState === 'on'}
        <p class="card-sub">Devices can use your WhaleRein Cloud account.</p>
      {:else if configuredMode === 'cloud'}
        <p class="card-sub">Devices can connect when the Cloud connection is ready.</p>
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

    {#if owner}
      <OwnerConnections {owner} allowRevoke={mode === 'standalone'} onChange={refreshOwner} />
      <PairingRequests requests={owner.pairingRequests} onDecision={refreshOwner} />
    {/if}

    <Card class="advanced-card">
      <details bind:open={advancedOpen}>
        <summary class="advanced-summary">
          Advanced{#if dirty}{' '}<span class="advanced-unsaved">· Unsaved changes</span>{/if}
        </summary>
        {#if advancedOpen}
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
                      <Button variant="secondary" size="sm" onclick={discardChanges}>
                        Discard
                      </Button>
                    {/if}
                  </div>
                {/if}

                {#if settings.error}
                  <Notice tone="warning" live>
                    {withNextAction(settings.error, 'Try again.')}
                  </Notice>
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
                  <span class="fact-value">{snapshot.cloud.authority ?? 'Not reported'}</span>
                </div>
                <div class="fact">
                  <span class="fact-label">Version</span>
                  <span class="fact-value">WhaleRein Hub {snapshot.build.version}</span>
                </div>
                <div class="fact">
                  <span class="fact-label">Build</span>
                  <span class="fact-value">
                    {snapshot.build.profile} · {snapshot.build.target}
                  </span>
                </div>
                <div class="fact">
                  <span class="fact-label">Uptime</span>
                  <span class="fact-value">{uptimeLabel}</span>
                </div>
                <div class="fact">
                  <span class="fact-label">Schema</span>
                  <span class="fact-value">{snapshot.schemaVersion}</span>
                </div>
                <div class="fact">
                  <span class="fact-label">Cloud</span>
                  <span class="fact-value inline">
                    <Badge tone={cloudStatusTone(cloudState)}>
                      {cloudStatusLabel(cloudState)}
                    </Badge>
                  </span>
                </div>
                <div class="fact">
                  <span class="fact-label">Remote access</span>
                  <span class="fact-value inline">
                    <Badge tone={remoteAccessTone(connectionState)}>
                      {remoteAccessLabel(connectionState)}
                    </Badge>
                  </span>
                </div>
                <div class="fact">
                  <span class="fact-label">Open channels</span>
                  <span class="fact-value">
                    {openChannelCount(snapshot)} of {snapshot.channels.length}
                  </span>
                </div>
                <div class="fact">
                  <span class="fact-label">Active watches</span>
                  <span class="fact-value">
                    {activeWatchCount(snapshot)} of {snapshot.watches.length}
                  </span>
                </div>
              </div>
            </section>

            <section class="advanced-section" aria-labelledby="errors-heading">
              <h3 id="errors-heading">Recent errors</h3>
              {#if recentErrors.length === 0}
                <p class="advanced-hint">No recent errors.</p>
              {:else}
                <ul class="error-list">
                  {#each recentErrors.slice(0, 5) as entry (entry.traceId || entry.code)}
                    <li class="error-item">
                      <div class="error-head">
                        <Badge tone="danger">{errorLayerLabel(entry.layer)}</Badge>
                        <span class="error-code">{entry.code}</span>
                        <span class="error-time">{formatErrorTime(entry.atUnixMs)}</span>
                      </div>
                      <p class="error-message">{plainDetail(entry.message, 240)}</p>
                      {#if entry.traceId}
                        <p class="error-trace">Trace {entry.traceId}</p>
                      {/if}
                    </li>
                  {/each}
                </ul>
              {/if}
            </section>

            <section class="advanced-section" aria-labelledby="diagnostics-heading">
              <h3 id="diagnostics-heading">Diagnostics</h3>
              <p class="advanced-hint">
                Local-only address for the runtime state page. It is never shared.
              </p>
              {#if diagnosticsLoading}
                <p class="advanced-hint" aria-live="polite">Reading the diagnostics address…</p>
              {:else if diagnostics?.endpoint}
                <div class="endpoint-row">
                  <code class="endpoint-value">{diagnostics.endpoint}</code>
                  <Button
                    variant="secondary"
                    size="sm"
                    aria-label="Copy diagnostics address"
                    onclick={copyEndpoint}
                  >
                    {endpointCopied ? 'Copied' : 'Copy'}
                  </Button>
                </div>
                <p class="advanced-hint">
                  Open <code>{diagnostics.endpoint}/debug/state</code> on this Mac.
                </p>
              {:else}
                <p class="advanced-hint">
                  {diagnosticsError
                    ? withNextAction(diagnosticsError, 'Try again in a moment.')
                    : 'The diagnostics listener is not running.'}
                </p>
                {#if diagnosticsError}
                  <div class="form-actions">
                    <Button variant="secondary" size="sm" onclick={loadDiagnostics}>
                      Try again
                    </Button>
                  </div>
                {/if}
              {/if}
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
        {/if}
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

<Dialog
  bind:open={codexSetupOpen}
  title={codexSetup?.plan.running ? 'Restart Codex?' : 'Open Codex?'}
  description="Choose the client you use. Hub shares saved sessions and live output with paired devices once it connects."
  closeLabel="Cancel Codex setup"
  onOpenChange={(open) => {
    if (!open && !codexWaiting && pendingSourceId === null) cancelCodexSetup();
  }}
>
  {#if codexSetup}
    <div class="codex-setup">
      {#if codexSetup.plan.automatic}
        <p>
          Finish any active tasks before confirming. Restarting Desktop closes the current app. For
          CLI, quit Codex in its terminal first. Hub then opens a new terminal for the shared
          connection.
        </p>
      {:else}
        <p>
          Use these commands to set up the custom socket. Finish any active tasks before quitting
          Codex.
        </p>
        {#if codexSetup.plan.serverCommand}
          <Button
            size="sm"
            variant="secondary"
            onclick={() =>
              codexSetup?.plan.serverCommand && copyCodexCommand(codexSetup.plan.serverCommand)}
          >
            Copy server command
          </Button>
        {/if}
        <Button
          size="sm"
          variant="secondary"
          onclick={() => codexSetup && copyCodexCommand(codexSetup.plan.cliCommand)}
        >
          Copy CLI command
        </Button>
        {#if codexSetup.plan.desktopCommand}
          <Button
            size="sm"
            variant="secondary"
            onclick={() =>
              codexSetup?.plan.desktopCommand && copyCodexCommand(codexSetup.plan.desktopCommand)}
          >
            Copy Desktop command
          </Button>
        {/if}
      {/if}
      {#if codexRestartError}<p role="alert">{codexRestartError}</p>{/if}
    </div>
  {/if}
  {#snippet actions()}
    <Button variant="secondary" disabled={pendingSourceId !== null} onclick={cancelCodexSetup}>
      Cancel
    </Button>
    {#if codexSetup?.plan.automatic}
      <Button
        variant="secondary"
        disabled={pendingSourceId !== null}
        onclick={() => confirmCodexRestart('cli')}
      >
        Open CLI &amp; connect
      </Button>
      {#if codexSetup.plan.desktopCommand}
        <Button
          variant="primary"
          disabled={pendingSourceId !== null}
          onclick={() => confirmCodexRestart('desktop')}
        >
          Restart Desktop &amp; connect
        </Button>
      {/if}
    {:else}
      <Button
        variant="primary"
        onclick={() => {
          codexWaiting = true;
          codexSetupOpen = false;
        }}
      >
        Wait for the socket
      </Button>
    {/if}
  {/snippet}
</Dialog>

<style>
  .codex-setup {
    display: grid;
    justify-items: start;
    gap: 0.5rem;
    margin-top: 1rem;
  }
</style>
