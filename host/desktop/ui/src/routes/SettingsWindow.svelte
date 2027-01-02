<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { Button, Notice, toast } from '@whalerein/ui';
  import {
    bridge,
    safeDetail,
    type CloudEnvironment,
    type OwnerSnapshot,
    type RuntimeSnapshot,
    type ServiceSettings,
    type SignInView,
    type SourceControl
  } from '../lib/bridge';
  import { mergeAgents, type Agent } from '../lib/format';
  import {
    appServerProductKey,
    appServerRestartToast,
    appServerUninstallConfirm,
    appServerUninstallRestartToast,
    productDisplayName
  } from '../lib/products';
  import CloudAccountSection from '../components/CloudAccountSection.svelte';
  import OwnerConnections from '../components/OwnerConnections.svelte';
  import SourceRow from '../components/SourceRow.svelte';
  import StandaloneEnrollModal from '../components/StandaloneEnrollModal.svelte';
  import StandaloneServerSection from '../components/StandaloneServerSection.svelte';
  import StatusBar from '../components/StatusBar.svelte';
  import { liveDeviceImpact } from '../lib/desktop';

  let snapshot = $state<RuntimeSnapshot | null>(null);
  let settings = $state<ServiceSettings | null>(null);
  let signIn = $state<SignInView | null>(null);
  let owner = $state<OwnerSnapshot | null>(null);
  let controls = $state<SourceControl[]>([]);
  let error = $state('');
  let agentsLoadError = $state('');
  let accountBusy = $state(false);
  let refreshing = $state(false);
  let pendingSourceId = $state<string | null>(null);
  let confirmingUninstall = $state(false);
  // One failed per-row action. A rejection recorded while reads stayed healthy
  // is a current backend refusal and remains visible until the next action. A
  // rejection observed alongside a failing refresh read is the stale
  // connectivity result of an outage and may clear once the row is healthy
  // again after recovery. `recordedAtRead` notices whether any successful
  // read has already confirmed the error as a current refusal.
  type SourceError = {
    detail: string;
    recordedAtRead: number;
    outageOrigin: boolean;
  };
  let sourceErrors = $state<Record<string, SourceError>>({});
  // Number of applied refresh reads. Used only to attribute a row error to an
  // outage: a read failure that arrives before a healthy read has completed.
  let completedReads = 0;
  let enrollOpen = $state(false);
  let revision = 0;
  let agentRevision = 0;
  let destroyed = false;
  // One refresh chain at a time. Requests that arrive while a chain is in
  // flight collapse into one pending rerun, so a slow discovery/handshake pass
  // cannot accumulate overlapping reads every 2 s.
  let refreshInFlight: Promise<void> | null = null;
  let refreshPending = false;
  // A return to a visible window commonly fires both `visibilitychange` and
  // `focus`; both should share one catch-up refresh chain, not queue two.
  let wakeInFlight = false;

  const agents = $derived(mergeAgents(snapshot, controls));
  const connection = $derived(snapshot?.cloud.state);
  const standalone = $derived(settings?.mode === 'standalone');
  const sessionExpired = $derived(signIn?.state === 'expired');
  const waiting = $derived(signIn?.state === 'waiting');
  const email = $derived(settings?.accountEmail);
  // Sharing writes need a durable authority for the selected mode: an active
  // Cloud session, or a bound self-hosted server.
  const standaloneUnbound = $derived(
    settings !== null && settings.mode === 'standalone' && settings.standalone === null
  );
  const cloudPaused = $derived(!standalone && (sessionExpired || !email));
  const sharingPaused = $derived(cloudPaused || standaloneUnbound);
  const pauseCopy = $derived(
    standaloneUnbound
      ? 'Connect a self-hosted server to change which agents are shared.'
      : sessionExpired
        ? 'Sign in again to change which agents are shared.'
        : 'Sign in to change which agents are shared.'
  );
  const pausedRowStatus = $derived(
    standaloneUnbound ? 'Paused until server connected' : 'Paused until signed in'
  );

  // A per-row action error describes the attempt that failed. A healthy read
  // is not proof that a rejection was stale: the backend can refuse a current
  // action while every read succeeds. Only an error recorded around an
  // observed read outage clears, and only once a later successful refresh
  // proves the row healthy again with the global connectivity notice gone.
  // Keep errors while sharing is paused or the row still needs attention.
  function clearRecoveredSourceErrors(freshAgents: Agent[]) {
    if (sharingPaused || Object.keys(sourceErrors).length === 0) return;
    const recovered = new Set(
      freshAgents.filter((agent) => agent.status === 'ready').map((agent) => agent.id)
    );
    let changed = false;
    const next = { ...sourceErrors };
    for (const [id, entry] of Object.entries(next)) {
      if (!entry.outageOrigin || !recovered.has(id)) continue;
      delete next[id];
      changed = true;
    }
    if (changed) sourceErrors = next;
  }

  function clearSourceError(id: string) {
    if (!(id in sourceErrors)) return;
    const next = { ...sourceErrors };
    delete next[id];
    sourceErrors = next;
  }

  function recordSourceError(id: string, detail: string) {
    sourceErrors = {
      ...sourceErrors,
      [id]: { detail, recordedAtRead: completedReads, outageOrigin: false }
    };
  }

  async function runRefresh() {
    const request = ++revision;
    const sourceRequest = agentRevision;
    // The owner snapshot already carries the canonical runtime snapshot built
    // for this read; deriving it here avoids a second runtime projection every
    // tick. The same read is shared with the slow source/discovery group below.
    const ownerRead = bridge.ownerSnapshot();
    const accountRead = Promise.all([
      ownerRead.catch(() => null),
      bridge.signInStatus(),
      bridge.serviceSettings()
    ])
      .then((result) => {
        if (destroyed || request !== revision) return;
        const [devices, status, selection] = result;
        if (devices) owner = devices;
        signIn = status;
        settings = selection;
        error = '';
      })
      .catch((cause) => {
        if (!destroyed && request === revision && !settings) error = safeDetail(cause);
      });
    // Slow discovery must not delay sign-in or device updates.
    const slowRead = Promise.allSettled([ownerRead, bridge.listSources()]).then(
      ([runtime, sources]) => {
        if (
          destroyed ||
          request !== revision ||
          sourceRequest !== agentRevision ||
          pendingSourceId ||
          refreshing
        )
          return;
        const runtimeSnapshot = runtime.status === 'fulfilled' ? runtime.value.runtime : null;
        const loadError =
          runtime.status === 'rejected'
            ? safeDetail(runtime.reason)
            : sources.status === 'rejected'
              ? safeDetail(sources.reason)
              : '';
        if (runtimeSnapshot) snapshot = runtimeSnapshot;
        if (loadError) {
          // A read failed while a row error was still unconfirmed by any
          // successful read: the action rejection belongs to this outage.
          let marked = false;
          const next = { ...sourceErrors };
          for (const [id, entry] of Object.entries(next)) {
            if (entry.outageOrigin || entry.recordedAtRead !== completedReads) continue;
            next[id] = { ...entry, outageOrigin: true };
            marked = true;
          }
          if (marked) sourceErrors = next;
        }
        if (sources.status === 'fulfilled') {
          controls = sources.value;
          if (runtimeSnapshot) {
            clearRecoveredSourceErrors(mergeAgents(runtimeSnapshot, sources.value));
          }
        }
        completedReads += 1;
        // Surface an initial/background read failure without replacing the
        // account and standalone shell that loaded independently. A successful
        // read clears the stale error; periodic refresh and Retry both retry.
        agentsLoadError = loadError;
      }
    );
    // Keep the chain in flight until both groups settle so a slow discovery
    // pass still counts as the one in-flight refresh.
    await Promise.all([accountRead, slowRead]);
  }

  function refresh(): Promise<void> {
    if (destroyed) return Promise.resolve();
    if (refreshInFlight) {
      refreshPending = true;
      return refreshInFlight;
    }
    const chain = (async () => {
      try {
        do {
          refreshPending = false;
          await runRefresh();
        } while (refreshPending && !destroyed);
      } finally {
        refreshInFlight = null;
      }
    })();
    refreshInFlight = chain;
    return chain;
  }

  // Focus/visibility catch-up. Hidden windows never refresh here, and the two
  // events from one return-to-window action collapse into a single chain.
  function wakeRefresh() {
    if (destroyed || document.visibilityState !== 'visible' || wakeInFlight) return;
    wakeInFlight = true;
    void refresh().finally(() => {
      wakeInFlight = false;
    });
  }

  async function accountAction(action: () => Promise<void>) {
    if (accountBusy) return;
    accountBusy = true;
    try {
      await action();
      await refresh();
    } catch (cause) {
      toast.error(safeDetail(cause));
    } finally {
      accountBusy = false;
    }
  }

  function signInWithBrowser() {
    return accountAction(() => bridge.beginCloudSignIn());
  }

  function cancelSignIn() {
    return accountAction(async () => {
      if (await bridge.confirmNative('Cancel sign-in?', 'You can sign in again at any time.'))
        await bridge.cancelCloudSignIn();
    });
  }

  function signOut() {
    return accountAction(async () => {
      const { clients } = await bridge.ownerSnapshot();
      if (
        await bridge.confirmNative(
          'Sign out of WhaleRein?',
          `Remote access on this computer will stop.${liveDeviceImpact(clients.length)}`
        )
      )
        await bridge.signOutCloud();
    });
  }

  function selectEnvironment(event: Event) {
    const select = event.currentTarget as HTMLSelectElement;
    const value = select.value as CloudEnvironment;
    return accountAction(() => bridge.switchServiceMode('cloud', value)).finally(() => {
      // The select is a one-way projection of the saved service settings. A
      // failed switch keeps the previous environment, so do not leave the
      // unapplied choice displayed.
      select.value = settings?.cloudEnvironment ?? 'production';
    });
  }

  function openPairing() {
    return accountAction(() => bridge.openPairingWindow());
  }

  function openEnroll() {
    enrollOpen = true;
  }

  async function enrolled(server: ServiceSettings) {
    // Render the persisted profile immediately; the periodic refresh then
    // reconciles it with the runtime's own projection.
    settings = server;
    await refresh();
  }

  async function refreshAgents() {
    if (refreshing || pendingSourceId || confirmingUninstall) return;
    refreshing = true;
    const req = ++agentRevision;
    try {
      const next = await bridge.listSources();
      if (destroyed || req !== agentRevision) return;
      controls = next;
      sourceErrors = {};
    } catch (cause) {
      if (!destroyed && req === agentRevision) toast.error(safeDetail(cause));
    } finally {
      refreshing = false;
      if (!destroyed) void refresh();
    }
  }

  async function applyAppServer(agent: Agent) {
    if (pendingSourceId || refreshing || confirmingUninstall) return;
    agentRevision += 1;
    pendingSourceId = agent.id;
    clearSourceError(agent.id);
    try {
      const result =
        appServerProductKey(agent.product) === 'opencode'
          ? await bridge.applyOpenCodeAppServer(agent.id)
          : await bridge.applyDshAppServer(agent.id);
      controls = result.sources;
      if (result.restartRequired) toast.info(appServerRestartToast(agent.product));
    } catch (cause) {
      recordSourceError(agent.id, safeDetail(cause));
    } finally {
      pendingSourceId = null;
      void refresh();
    }
  }

  async function reinstallPlugin(agent: Agent) {
    if (pendingSourceId || refreshing || confirmingUninstall) return;
    const product = appServerProductKey(agent.product);
    if (!product) return;
    agentRevision += 1;
    pendingSourceId = agent.id;
    clearSourceError(agent.id);
    try {
      const result = await bridge.reinstallAppServer(product, agent.id);
      controls = result.sources;
      if (result.restartRequired) toast.info(appServerRestartToast(agent.product));
    } catch (cause) {
      recordSourceError(agent.id, safeDetail(cause));
    } finally {
      pendingSourceId = null;
      void refresh();
    }
  }

  async function uninstallPlugin(agent: Agent) {
    if (pendingSourceId || refreshing || confirmingUninstall) return;
    const product = appServerProductKey(agent.product);
    if (!product) return;
    confirmingUninstall = true;
    let confirmed = false;
    try {
      const confirmCopy = appServerUninstallConfirm(agent.product, agent.label);
      confirmed = await bridge.confirmNative(confirmCopy.title, confirmCopy.message);
    } catch (cause) {
      recordSourceError(agent.id, safeDetail(cause));
      return;
    } finally {
      confirmingUninstall = false;
    }
    if (!confirmed || pendingSourceId || refreshing) return;
    agentRevision += 1;
    pendingSourceId = agent.id;
    clearSourceError(agent.id);
    try {
      const result = await bridge.uninstallAppServer(product, agent.id);
      controls = result.sources;
      if (result.restartRequired) {
        toast.info(appServerUninstallRestartToast(agent.product));
      } else {
        toast.info(`${productDisplayName(agent.product)} plugin uninstalled.`);
      }
    } catch (cause) {
      recordSourceError(agent.id, safeDetail(cause));
    } finally {
      pendingSourceId = null;
      void refresh();
    }
  }

  async function toggleSource(agent: Agent, enabled: boolean) {
    if (pendingSourceId || refreshing || confirmingUninstall) return;
    agentRevision += 1;
    const hadFocus =
      document.activeElement?.closest('li.agent')?.getAttribute('data-agent-id') === agent.id;
    pendingSourceId = agent.id;
    controls = controls.map((control) =>
      control.id === agent.id ? { ...control, remoteEnabled: enabled } : control
    );
    clearSourceError(agent.id);
    let currentId = agent.id;
    try {
      const next = await bridge.setSourceRemoteEnabled(agent.id, enabled);
      controls = next;
      currentId =
        (
          next.find((item) => item.id === agent.id) ??
          next.find((item) => item.product === agent.product && item.label === agent.label)
        )?.id ?? agent.id;
    } catch (cause) {
      controls = controls.map((control) =>
        control.id === agent.id ? { ...control, remoteEnabled: agent.remoteEnabled } : control
      );
      recordSourceError(agent.id, safeDetail(cause));
    } finally {
      pendingSourceId = null;
      if (hadFocus) {
        await tick();
        const row = Array.from(document.querySelectorAll<HTMLElement>('li.agent')).find(
          (node) => node.dataset.agentId === currentId
        );
        row?.querySelector<HTMLElement>('[role="switch"]')?.focus();
      }
      void refresh();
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
    // Returning to a visible window catches up once; hidden windows do not poll.
    const onVisibilityChange = () => wakeRefresh();
    document.addEventListener('visibilitychange', onVisibilityChange);
    // Presence and transport status can change while no local command is running.
    const timer = setInterval(() => {
      if (document.visibilityState === 'visible') void refresh();
    }, 2000);
    return () => {
      destroyed = true;
      clearInterval(timer);
      document.removeEventListener('visibilitychange', onVisibilityChange);
      unsubscribe?.();
    };
  });
</script>

<svelte:window onfocus={wakeRefresh} />

<main class="hub-window">
  <h1 class="sr-only">WhaleRein Hub</h1>
  <div class="hub-content">
    {#if error}
      <Notice tone="danger" live>{error}</Notice>
      <Button variant="secondary" size="sm" onclick={refresh}>Try again</Button>
    {:else if !settings}
      <p role="status">Loading Hub…</p>
    {:else}
      {#if settings.allowEnvironmentSelection && !standalone}
        <label class="debug-bar">
          <strong>{settings.buildChannel === 'preview' ? 'PREVIEW' : 'DEBUG'}</strong> Cloud
          environment
          <select
            aria-label="Cloud environment"
            value={settings.cloudEnvironment}
            disabled={accountBusy || waiting}
            onchange={selectEnvironment}
          >
            <option value="production">Production</option>
            <option value="staging">Staging</option>
            <option value="local">Local</option>
          </select>
        </label>
      {/if}
      {#if standalone}
        <StandaloneServerSection
          {settings}
          {owner}
          busy={accountBusy}
          loadError={agentsLoadError}
          onPair={openPairing}
          onEnroll={openEnroll}
          onOwnerChange={refresh}
        />
      {:else}
        <CloudAccountSection
          {settings}
          {signIn}
          {connection}
          busy={accountBusy}
          onSignIn={signInWithBrowser}
          onCancelSignIn={cancelSignIn}
          onSignOut={signOut}
          onReopenBrowser={() => accountAction(() => bridge.openExternalUrl(signIn?.url ?? ''))}
        >
          <div class="sign-in-divider" aria-hidden="true"></div>
          <Button variant="secondary" disabled={accountBusy} onclick={openEnroll}>
            Connect self-hosted server…
          </Button>
          <p class="sign-in-hint">
            Self-hosted server? Paste the enrollment code from your own WhaleRein Access server.
          </p>
        </CloudAccountSection>
        {#if settings.error}<Notice tone="danger" live>{settings.error}</Notice>{/if}
      {/if}

      <section aria-labelledby="agents-heading">
        <h2 id="agents-heading" class="group-heading">Agents</h2>
        {#if sharingPaused && agents.length > 0}
          <p class="group-detail" role="status">{pauseCopy}</p>
        {/if}
        {#if agentsLoadError && !settings.error}
          <Notice tone="danger" live>
            <p>{agentsLoadError}</p>
            <Button
              size="sm"
              variant="secondary"
              disabled={refreshing}
              onclick={() => void refresh()}
            >
              Retry
            </Button>
          </Notice>
        {/if}
        {#if agents.length === 0}
          <div class="inset-group inset-row">
            <span>No local agents found.</span>
            <Button size="sm" variant="secondary" disabled={refreshing} onclick={refreshAgents}>
              Refresh agents
            </Button>
          </div>
        {:else}
          <ul class="inset-group agent-list">
            {#each agents as agent (agent.id)}
              <SourceRow
                {agent}
                paused={sharingPaused}
                pausedStatus={pausedRowStatus}
                busy={pendingSourceId !== null || refreshing || confirmingUninstall}
                pending={pendingSourceId === agent.id}
                error={sourceErrors[agent.id]?.detail}
                onToggle={toggleSource}
                onAppServerAction={applyAppServer}
                onReinstallPlugin={reinstallPlugin}
                onUninstallPlugin={uninstallPlugin}
              />
            {/each}
          </ul>
        {/if}
      </section>
      {#if !standalone && owner && email}
        <OwnerConnections
          {owner}
          allowRevoke={false}
          loadError={agentsLoadError}
          onChange={refresh}
        />
      {/if}
    {/if}
  </div>
  <StatusBar version={snapshot?.build.version} hostname={settings?.hostName}>
    <Button
      size="sm"
      variant="ghost"
      onclick={() => accountAction(() => bridge.openAdvancedWindow())}
    >
      Advanced
      <svg width="11" height="11" viewBox="0 0 12 12" fill="none" aria-hidden="true">
        <path
          d="M4.5 2.75L7.75 6L4.5 9.25"
          stroke="currentColor"
          stroke-width="1.5"
          stroke-linecap="round"
          stroke-linejoin="round"
        />
      </svg>
    </Button>
  </StatusBar>
</main>

<StandaloneEnrollModal
  bind:open={enrollOpen}
  defaultDisplayName={settings?.hostName ?? 'WhaleRein Hub'}
  onEnrolled={enrolled}
/>

<style>
  .sign-in-divider {
    width: 100%;
    height: 1px;
    background: var(--hub-hairline);
  }
  .sign-in-hint {
    max-width: 42ch;
    margin: 0;
    color: var(--wr-text-muted);
    font-size: 12px;
  }
</style>
