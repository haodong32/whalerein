<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { Button, Notice, toast } from '@whalerein/ui';
  import {
    bridge,
    safeDetail,
    type CloudEnvironment,
    type CodexClient,
    type CodexConnection,
    type OwnerSnapshot,
    type RuntimeSnapshot,
    type ServiceSettings,
    type SignInView,
    type SourceControl
  } from '../lib/bridge';
  import { mergeAgents, type Agent } from '../lib/format';
  import CloudAccountSection from '../components/CloudAccountSection.svelte';
  import OwnerConnections from '../components/OwnerConnections.svelte';
  import SourceRow from '../components/SourceRow.svelte';
  import StandaloneEnrollModal from '../components/StandaloneEnrollModal.svelte';
  import StandaloneServerSection from '../components/StandaloneServerSection.svelte';
  import StatusBar from '../components/StatusBar.svelte';
  import { copyText, liveDeviceImpact } from '../lib/desktop';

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
  let sourceErrors = $state<Record<string, string>>({});
  let enrollOpen = $state(false);
  let codexSetup = $state<{
    id: string;
    plan: Extract<CodexConnection, { state: 'setup' }>;
  } | null>(null);
  let codexWaiting = $state(false);
  // Identifies the current setup flow so a close cancels in-flight connect and
  // restart completions instead of letting them reopen or re-arm the flow.
  let codexSession = 0;
  let revision = 0;
  let agentRevision = 0;
  let destroyed = false;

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

  async function refresh() {
    const request = ++revision;
    const sourceRequest = agentRevision;
    const accountRead = Promise.all([
      bridge.ownerSnapshot().catch(() => null),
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
    void Promise.allSettled([bridge.runtimeSnapshot(), bridge.listSources()]).then(
      ([runtime, sources]) => {
        if (
          destroyed ||
          request !== revision ||
          sourceRequest !== agentRevision ||
          pendingSourceId ||
          refreshing
        )
          return;
        const loadError =
          runtime.status === 'rejected'
            ? safeDetail(runtime.reason)
            : sources.status === 'rejected'
              ? safeDetail(sources.reason)
              : '';
        if (runtime.status === 'fulfilled') snapshot = runtime.value;
        if (sources.status === 'fulfilled') {
          controls = sources.value;
          if (
            codexWaiting &&
            codexSetup &&
            controls.some(
              (source) =>
                source.id === codexSetup?.id &&
                (source.status === 'off' || source.status === 'ready')
            )
          )
            void connectCodex(codexSetup.id);
        }
        // Surface an initial/background read failure without replacing the
        // account and standalone shell that loaded independently. A successful
        // read clears the stale error; periodic refresh and Retry both retry.
        agentsLoadError = loadError;
      }
    );
    await accountRead;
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
    if (refreshing || pendingSourceId) return;
    refreshing = true;
    agentRevision += 1;
    try {
      controls = await bridge.listSources();
      sourceErrors = {};
    } catch (cause) {
      toast.error(safeDetail(cause));
    } finally {
      refreshing = false;
      void refresh();
    }
  }

  async function applyAppServer(agent: Agent) {
    if (pendingSourceId) return;
    agentRevision += 1;
    pendingSourceId = agent.id;
    sourceErrors = { ...sourceErrors, [agent.id]: '' };
    try {
      const result = await bridge.applyDshAppServer(agent.id);
      controls = result.sources;
      if (result.restartRequired) toast.info('Quit and reopen this DSH profile to finish setup.');
    } catch (cause) {
      sourceErrors = { ...sourceErrors, [agent.id]: safeDetail(cause) };
    } finally {
      pendingSourceId = null;
      void refresh();
    }
  }

  async function connectCodex(id: string) {
    if (pendingSourceId) return;
    const session = ++codexSession;
    agentRevision += 1;
    pendingSourceId = id;
    try {
      const result = await bridge.connectCodex(id);
      if (session !== codexSession) return;
      if (result.state === 'connected') {
        controls = result.sources;
        codexSetup = null;
        codexWaiting = false;
        toast.success('Codex connected and sharing');
      } else {
        codexSetup = { id, plan: result };
        if (!codexWaiting) {
          await tick();
          document.getElementById('codex-setup')?.focus();
        }
      }
    } catch (cause) {
      if (session !== codexSession) return;
      codexWaiting = false;
      toast.error(safeDetail(cause));
    } finally {
      pendingSourceId = null;
    }
  }

  function closeCodexSetup() {
    codexSession += 1;
    codexSetup = null;
    codexWaiting = false;
  }

  async function startCodex(client: CodexClient) {
    const setup = codexSetup;
    if (!setup || pendingSourceId) return;
    const session = codexSession;
    pendingSourceId = setup.id;
    try {
      if (
        await bridge.confirmNative(
          client === 'desktop' ? 'Restart Codex Desktop?' : 'Open Codex CLI?',
          client === 'desktop'
            ? 'The desktop app will close briefly and reopen using the shared App Server.'
            : 'A terminal will open with the shared App Server.'
        )
      ) {
        if (session !== codexSession) return;
        await bridge.restartCodexClient(setup.id, client);
        if (session !== codexSession) return;
        codexWaiting = true;
      }
    } catch (cause) {
      if (session === codexSession) toast.error(safeDetail(cause));
    } finally {
      pendingSourceId = null;
      if (codexWaiting && session === codexSession) void refresh();
    }
  }

  async function toggleSource(agent: Agent, enabled: boolean) {
    if (pendingSourceId || refreshing) return;
    agentRevision += 1;
    const hadFocus =
      document.activeElement?.closest('li.agent')?.getAttribute('data-agent-id') === agent.id;
    pendingSourceId = agent.id;
    controls = controls.map((control) =>
      control.id === agent.id ? { ...control, remoteEnabled: enabled } : control
    );
    sourceErrors = { ...sourceErrors, [agent.id]: '' };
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
      sourceErrors = { ...sourceErrors, [agent.id]: safeDetail(cause) };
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
    let stopConnect: (() => void) | undefined;
    void bridge
      .onStateChanged(refresh)
      .then((stop) => {
        if (destroyed) stop();
        else unsubscribe = stop;
      })
      .catch(() => {});
    void bridge
      .onConnectCodex(connectCodex)
      .then((stop) => {
        if (destroyed) stop();
        else stopConnect = stop;
      })
      .catch(() => {});
    void refresh().then(() => {
      const id = new URLSearchParams(location.hash.split('?')[1]).get('connectCodex');
      if (id && !destroyed) void connectCodex(id);
    });
    // Presence and transport status can change while no local command is running.
    const timer = setInterval(() => void refresh(), 2000);
    return () => {
      destroyed = true;
      clearInterval(timer);
      unsubscribe?.();
      stopConnect?.();
    };
  });
</script>

<svelte:window onfocus={() => void refresh()} />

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
                busy={pendingSourceId !== null || refreshing}
                pending={pendingSourceId === agent.id}
                error={sourceErrors[agent.id]}
                onToggle={toggleSource}
                onAppServerAction={applyAppServer}
                onConnectCodex={(item) => connectCodex(item.id)}
              >
                {#if codexSetup?.id === agent.id}
                  <div class="codex-setup" id="codex-setup" tabindex="-1">
                    {#if codexWaiting}
                      <p role="status">Waiting for Codex App Server…</p>
                    {:else}
                      <p>Open Codex with the shared App Server.</p>
                    {/if}
                    {#if codexSetup.plan.automatic}
                      <div class="row-actions">
                        {#if codexSetup.plan.desktopCommand}
                          <Button
                            size="sm"
                            variant="secondary"
                            disabled={pendingSourceId !== null}
                            onclick={() => startCodex('desktop')}
                          >
                            Restart Codex Desktop
                          </Button>
                        {/if}
                        <Button
                          size="sm"
                          variant="secondary"
                          disabled={pendingSourceId !== null}
                          onclick={() => startCodex('cli')}
                        >
                          Open Codex CLI
                        </Button>
                      </div>
                    {/if}
                    <details open={!codexSetup.plan.automatic}>
                      <summary>Manual setup commands</summary>
                      {#each [['Start App Server', codexSetup.plan.serverCommand], ['Codex CLI', codexSetup.plan.cliCommand], ['Codex Desktop', codexSetup.plan.desktopCommand]] as [label, command] (label)}
                        {#if command}
                          <p>{label}</p>
                          <code>{command}</code>
                          <Button
                            size="sm"
                            variant="ghost"
                            aria-label={`Copy ${label} command`}
                            onclick={() => copyText(command, 'Command')}
                          >
                            Copy
                          </Button>
                        {/if}
                      {/each}
                    </details>
                    <Button size="sm" variant="ghost" onclick={closeCodexSetup}>Close setup</Button>
                  </div>
                {/if}
              </SourceRow>
            {/each}
          </ul>
        {/if}
      </section>
      {#if !standalone && owner && email}
        <OwnerConnections {owner} allowRevoke={false} onChange={refresh} />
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
