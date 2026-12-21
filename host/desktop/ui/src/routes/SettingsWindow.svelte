<script lang="ts">
  import darkMark from '../../../../../assets/brand/svg/whalerein-mark-dark.svg';
  import lightMark from '../../../../../assets/brand/svg/whalerein-mark-light.svg';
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
  import { mergeAgents, formatFingerprint, type Agent } from '../lib/format';
  import OwnerConnections from '../components/OwnerConnections.svelte';
  import PairingRequests from '../components/PairingRequests.svelte';
  import SourceRow from '../components/SourceRow.svelte';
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
  const relayConfigured = $derived(Boolean(settings?.standaloneRelay));
  // Standalone always reports CloudState::Disabled; relay configuration and
  // the runtime's service error are the available Standalone signals.
  const standaloneReady = $derived(standalone && relayConfigured && !settings?.error);
  const sharingPaused = $derived(sessionExpired || (!standalone && !email));
  const status = $derived.by(() => {
    if (standalone) {
      if (!relayConfigured) return 'Relay address unset';
      if (settings?.error) return 'Relay offline';
      return '';
    }
    if (connection === 'ready') return '';
    if (connection === 'connecting') return 'Connecting…';
    if (connection === 'degraded') return 'Reconnecting…';
    if (email) return 'Relay offline';
    return '';
  });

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
        // account and relay shell that loaded independently. A successful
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

  function useCloud() {
    return accountAction(async () => {
      const { clients } = await bridge.ownerSnapshot();
      if (
        await bridge.confirmNative(
          'Use WhaleRein Cloud?',
          `This computer will stop using the Standalone relay.${liveDeviceImpact(clients.length)}`
        )
      )
        await bridge.switchServiceMode('cloud', settings?.cloudEnvironment ?? 'production');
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
          <strong>DEBUG</strong> Cloud environment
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
        <section aria-labelledby="relay-heading">
          <h2 id="relay-heading" class="group-heading">Standalone Relay</h2>
          <div class="inset-group">
            <div class="inset-row">
              <div class="row-copy">
                <strong>
                  <span class="status-dot" data-ready={standaloneReady}></span>
                  {standaloneReady ? 'Local relay configured' : status || 'Local relay'}
                </strong>
                {#if settings.fingerprint}<small>
                    {formatFingerprint(settings.fingerprint)}
                  </small>{/if}
              </div>
              <div class="row-actions">
                <Button
                  size="sm"
                  variant="secondary"
                  disabled={!standaloneReady}
                  onclick={() => accountAction(() => bridge.openPairingWindow())}
                >
                  Pair device
                </Button>
                <Button size="sm" variant="ghost" disabled={accountBusy} onclick={useCloud}>
                  Use Cloud
                </Button>
              </div>
            </div>
          </div>
        </section>
        {#if owner}
          <PairingRequests requests={owner.pairingRequests} onDecision={refresh} />
        {/if}
      {:else if waiting}
        <section class="inset-group sign-in" aria-labelledby="sign-in-heading">
          <p class="waiting-label" role="status">Waiting for browser…</p>
          <h2 id="sign-in-heading">Continue in your browser</h2>
          <p>Hub connects automatically when you finish signing in.</p>
          {#if signIn?.error}<p class="sign-in-error" role="status">{signIn.error}</p>{/if}
          <div class="row-actions">
            {#if signIn?.url}
              <Button
                size="sm"
                variant="secondary"
                onclick={() => accountAction(() => bridge.openExternalUrl(signIn?.url ?? ''))}
              >
                Reopen browser
              </Button>
            {/if}
            <Button size="sm" variant="ghost" disabled={accountBusy} onclick={cancelSignIn}>
              Cancel
            </Button>
          </div>
        </section>
      {:else if sessionExpired || email}
        <section aria-labelledby="account-heading">
          <h2 id="account-heading" class="group-heading">Account</h2>
          <div class="inset-group">
            <div class="inset-row account-row">
              {#if sessionExpired}
                <div class="row-copy" role="status">
                  <strong>
                    <span class="status-dot status-dot--warning"></span> Session expired
                  </strong>
                  <small>Sign in again to resume remote access.</small>
                </div>
                <Button
                  size="sm"
                  disabled={accountBusy}
                  onclick={() => accountAction(() => bridge.beginCloudSignIn())}
                >
                  Sign in
                </Button>
              {:else}
                <div class="account-address">
                  <span class="status-dot" data-ready={connection === 'ready'}></span>
                  <strong title={email ?? undefined}>{email}</strong>
                </div>
                <Button size="sm" variant="secondary" disabled={accountBusy} onclick={signOut}>
                  Sign out
                </Button>
              {/if}
            </div>
          </div>
          {#if status && !sessionExpired}<p class="group-detail" role="status">{status}</p>{/if}
        </section>
      {:else}
        <section class="inset-group sign-in" aria-labelledby="sign-in-heading">
          <picture>
            <source media="(prefers-color-scheme: dark)" srcset={lightMark} />
            <img src={darkMark} class="sign-in-mark" alt="" width="26" height="26" />
          </picture>
          <h2 id="sign-in-heading">Sign in to WhaleRein</h2>
          <p>Access local DSH and Codex sessions from your phone or CLI.</p>
          {#if signIn?.error}<p class="sign-in-error" role="status">{signIn.error}</p>{/if}
          <Button
            disabled={accountBusy}
            onclick={() => accountAction(() => bridge.beginCloudSignIn())}
          >
            Sign in with browser
          </Button>
        </section>
      {/if}

      {#if settings.error}<Notice tone="danger" live>{settings.error}</Notice>{/if}

      <section aria-labelledby="agents-heading">
        <h2 id="agents-heading" class="group-heading">Agents</h2>
        {#if sharingPaused && agents.length > 0}
          <p class="group-detail" role="status">
            {sessionExpired
              ? 'Sign in again to change which agents are shared.'
              : 'Sign in to change which agents are shared.'}
          </p>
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
      {#if owner && (email || standalone)}
        <OwnerConnections {owner} allowRevoke={standalone} onChange={refresh} />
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
