<script lang="ts">
  import { Button, Switch } from '@whalerein/ui';
  import { ContextMenu } from 'bits-ui';
  import { untrack, type Snippet } from 'svelte';
  import { bridge, type AgentIncarnation } from '../lib/bridge';
  import { agentStatusLabel, formatUptime, plainDetail, type Agent } from '../lib/format';
  import { copyText } from '../lib/desktop';
  import { productDisplayName, productIcon } from '../lib/products';

  let {
    agent,
    paused = false,
    pausedStatus = 'Paused until signed in',
    pending = false,
    busy = false,
    error = '',
    onToggle,
    onAppServerAction,
    onReinstallPlugin,
    onUninstallPlugin,
    children
  }: {
    agent: Agent;
    paused?: boolean;
    pausedStatus?: string;
    pending?: boolean;
    busy?: boolean;
    error?: string;
    onToggle: (agent: Agent, enabled: boolean) => void;
    onAppServerAction: (agent: Agent) => void;
    onReinstallPlugin?: (agent: Agent) => void;
    onUninstallPlugin?: (agent: Agent) => void;
    children?: Snippet;
  } = $props();

  const productName = $derived(productDisplayName(agent.product));
  // The `acp` product key covers the first-class Antigravity agent and every
  // custom ACP agent, so the row's own label/profile picks its mark.
  const icon = $derived(productIcon(agent.product, { label: agent.label, profile: agent.profile }));
  // App Server copy names the product, so every product's rows read as its own
  // setup/update/restart flow instead of the DSH one.
  const appServerStates = $derived({
    missing: { detail: 'Plugin not installed', action: 'Install' },
    update: { detail: 'Plugin update required', action: 'Update' },
    restart: { detail: `Restart this ${productName} profile`, action: null },
    unhealthy: { detail: 'Plugin unavailable', action: 'Repair' },
    conflict: { detail: 'Plugin conflict', action: 'Repair' },
    unsupported: { detail: `${productName} is not supported on this device.`, action: null },
    ready: { detail: null, action: null }
  } as const);
  const appServer = $derived(agent.appServer && appServerStates[agent.appServer.state]);
  const pluginAction = $derived(agent.appServer?.repairable ? appServer?.action : null);
  const canManagePlugin = $derived(
    Boolean(
      agent.appServer &&
      agent.appServer.state !== 'missing' &&
      agent.appServer.state !== 'unsupported'
    )
  );
  const hasContextMenu = $derived(Boolean(agent.agentId || canManagePlugin));
  const pluginVersion = $derived(
    agent.appServer?.installedVersion ?? agent.appServer?.runningVersion ?? null
  );
  // An unsupported App Server is a product/device limitation, not a plugin state:
  // the backend names the exact cause when it has one, otherwise the row states
  // the product-named fallback and keeps the switch explainable below.
  const unsupportedDetail = $derived(
    agent.appServer?.state === 'unsupported' ? agent.appServer.detail : null
  );
  const switchDisabled = $derived(busy || !agent.canToggle || paused);
  const status = $derived(
    pending
      ? 'Working…'
      : paused && agent.remoteEnabled
        ? pausedStatus
        : (unsupportedDetail ?? appServer?.detail ?? agentStatusLabel(agent.status))
  );
  // The model computes a short next step or reason for every status (not only
  // blockers), and the backend's control `detail` is defined for display. Show
  // it whenever one exists so needsRestart/unsupported/notRunning explanations
  // are not lost behind the generic status label.
  const issue = $derived(
    error || (unsupportedDetail ? '' : plainDetail(agent.appServer?.detail ?? agent.detail))
  );

  let expanded = $state(false);
  let loadingDetails = $state(false);
  let incarnation = $state<AgentIncarnation | null>(null);
  let detailsRequest = 0;

  const endpointLabel = $derived(
    agent.status === 'ready' && incarnation?.endpoint
      ? incarnation.endpoint
      : agent.profile || 'Local endpoint'
  );
  const runtimeMeta = $derived.by(() => {
    if (agent.status !== 'ready') return status;
    if (loadingDetails) return 'Loading runtime details…';
    if (!incarnation) return 'Attached';
    const parts: string[] = [];
    if (incarnation.startedAtUnixMs) {
      const secs = Math.max(0, Math.floor((Date.now() - incarnation.startedAtUnixMs) / 1000));
      parts.push(`Connected ${formatUptime(secs)}`);
    }
    if (incarnation.currentInstanceId) {
      parts.push(`Incarnation ${incarnation.currentInstanceId.slice(0, 8)}`);
    }
    return parts.join(' · ') || 'Attached';
  });

  let loadedAgentId: string | null = null;
  let inFlightAgentId: string | null = null;

  function resetDetails() {
    detailsRequest += 1;
    loadingDetails = false;
    incarnation = null;
    loadedAgentId = null;
    inFlightAgentId = null;
  }

  async function loadDetails(agentId: string) {
    if (inFlightAgentId === agentId) return;
    const req = ++detailsRequest;
    inFlightAgentId = agentId;
    const isSameLoaded = loadedAgentId === agentId && incarnation !== null;
    if (!isSameLoaded) loadingDetails = true;
    try {
      const result = await bridge.ownerAgentIncarnation(agentId);
      if (detailsRequest === req) {
        incarnation = result;
        loadedAgentId = agentId;
      }
    } catch {
      if (detailsRequest === req) {
        incarnation = null;
        loadedAgentId = null;
      }
    } finally {
      if (detailsRequest === req) {
        loadingDetails = false;
        inFlightAgentId = null;
      }
    }
  }

  // Expanded details describe the current incarnation/endpoint. Re-read them
  // whenever the parent's Agent projection changes while the panel is open
  // (failure, restart/new incarnation, or an agentId change) and clear stale
  // facts immediately when the row is no longer ready. When the same ready
  // agentId refreshes on the 2-second poll, update in place without wiping the
  // displayed details to a loading placeholder. `untrack` keeps the fetch
  // state writes from retriggering this effect.
  $effect(() => {
    if (!expanded) {
      untrack(resetDetails);
      return;
    }
    const current = agent;
    const agentId = current.agentId;
    const ready = current.status === 'ready';
    untrack(() => {
      if (!agentId || !ready) {
        resetDetails();
        return;
      }
      if (loadedAgentId !== agentId) resetDetails();
      void loadDetails(agentId);
    });
  });

  function toggleDetails() {
    expanded = !expanded;
    if (!expanded) resetDetails();
  }
</script>

<li class="agent" data-agent-id={agent.id} aria-busy={pending || undefined}>
  <ContextMenu.Root>
    <ContextMenu.Trigger class="inset-row agent-main">
      <button
        type="button"
        class="agent-disclosure"
        aria-expanded={expanded}
        onclick={() => void toggleDetails()}
      >
        <span class="agent-icon">
          {#if icon}
            <img
              class={icon.className}
              src={icon.src}
              alt={icon.alt}
              width={icon.width}
              height={icon.height}
            />
          {/if}
          <span class="status-dot" data-ready={agent.status === 'ready' && !paused}></span>
        </span>
        <span class="row-copy agent-copy">
          <span class="agent-title">
            <h3>{agent.label}</h3>
            <svg
              class="disclosure-chevron"
              data-open={expanded || undefined}
              width="12"
              height="12"
              viewBox="0 0 12 12"
              fill="none"
              aria-hidden="true"
            >
              <path
                d="M4.5 2.75L7.75 6L4.5 9.25"
                stroke="currentColor"
                stroke-width="1.5"
                stroke-linecap="round"
                stroke-linejoin="round"
              />
            </svg>
          </span>
          <small aria-live="polite">{status}</small>
        </span>
      </button>
      {#if pluginAction}
        <Button
          size="sm"
          variant="secondary"
          disabled={busy}
          aria-label={`${pluginAction} ${productName} App Server for ${agent.label}`}
          onclick={() => onAppServerAction(agent)}
        >
          {pluginAction}
        </Button>
      {:else}
        <div class="row-actions">
          <Switch
            checked={agent.remoteEnabled}
            disabled={switchDisabled}
            onCheckedChange={(enabled) => onToggle(agent, enabled)}
            aria-label={`Remote control for ${agent.label}`}
          />
        </div>
      {/if}
    </ContextMenu.Trigger>
    {#if hasContextMenu}
      <ContextMenu.Portal>
        <ContextMenu.Content class="wr-floating wr-menu" collisionPadding={12}>
          {#if agent.agentId}
            <ContextMenu.Item
              class="wr-menu-item"
              onSelect={() => copyText(agent.agentId ?? '', 'Agent ID')}
            >
              Copy Agent ID
            </ContextMenu.Item>
          {/if}
          {#if agent.agentId && canManagePlugin}
            <ContextMenu.Separator class="menu-separator" />
          {/if}
          {#if canManagePlugin}
            <ContextMenu.Item
              class="wr-menu-item"
              disabled={busy}
              onSelect={() => onReinstallPlugin?.(agent)}
            >
              Reinstall plugin
            </ContextMenu.Item>
            <ContextMenu.Item
              class="wr-menu-item wr-menu-item--danger"
              disabled={busy}
              onSelect={() => onUninstallPlugin?.(agent)}
            >
              Uninstall plugin…
            </ContextMenu.Item>
          {/if}
          {#if agent.agentId}
            <ContextMenu.Item class="wr-menu-item" disabled>Forget Agent…</ContextMenu.Item>
          {/if}
        </ContextMenu.Content>
      </ContextMenu.Portal>
    {/if}
  </ContextMenu.Root>
  {#if expanded}
    <div class="agent-details-wrap">
      <div class="agent-details">
        {#if agent.agentId}
          <div class="detail-row">
            <span class="detail-key">Agent ID</span>
            <span class="detail-val">
              <span class="detail-id mono" title={agent.agentId}>{agent.agentId}</span>
              <button
                type="button"
                class="copy-inline"
                title="Copy Agent ID"
                aria-label={`Copy Agent ID for ${agent.label}`}
                onclick={() => copyText(agent.agentId ?? '', 'Agent ID')}
              >
                <svg width="13" height="13" viewBox="0 0 16 16" fill="none" aria-hidden="true">
                  <rect
                    x="5.5"
                    y="5.5"
                    width="8"
                    height="8"
                    rx="1.5"
                    stroke="currentColor"
                    stroke-width="1.35"
                  />
                  <path
                    d="M3.5 10.5H3a1 1 0 0 1-1-1v-6a1 1 0 0 1 1-1h6a1 1 0 0 1 1 1v.5"
                    stroke="currentColor"
                    stroke-width="1.35"
                    stroke-linecap="round"
                  />
                </svg>
              </button>
            </span>
          </div>
        {/if}
        <div class="detail-row">
          <span class="detail-key">Endpoint</span>
          <span class="detail-val mono">{endpointLabel}</span>
        </div>
        <div class="detail-row">
          <span class="detail-key">Access</span>
          <span class="detail-val">Sessions · Approvals · Live watch</span>
        </div>
        <div class="detail-footer">
          <span class="detail-meta mono">{runtimeMeta}</span>
          {#if agent.clients > 0}
            <span class="detail-meta">
              {agent.clients} active {agent.clients === 1 ? 'device' : 'devices'}
            </span>
          {/if}
        </div>
        {#if canManagePlugin}
          <div class="detail-plugin-row">
            <span class="detail-plugin-label">
              <span class="detail-key">Plugin</span>
              {#if pluginVersion}
                <span class="detail-meta mono">v{pluginVersion}</span>
              {/if}
            </span>
            <span class="detail-actions">
              <Button
                size="sm"
                variant="secondary"
                disabled={busy}
                aria-label={`Reinstall ${productName} plugin for ${agent.label}`}
                onclick={() => onReinstallPlugin?.(agent)}
              >
                Reinstall
              </Button>
              <Button
                size="sm"
                variant="ghost"
                class="plugin-uninstall-btn"
                disabled={busy}
                aria-label={`Uninstall ${productName} plugin for ${agent.label}`}
                onclick={() => onUninstallPlugin?.(agent)}
              >
                Uninstall…
              </Button>
            </span>
          </div>
        {/if}
      </div>
    </div>
  {/if}
  {#if issue}<p class="agent-detail" role={error ? 'alert' : undefined}>{issue}</p>{/if}
  {@render children?.()}
</li>

<style>
  .agent > :global(.agent-main) {
    min-height: 55px;
  }
  .agent-disclosure {
    display: flex;
    align-items: center;
    gap: 10px;
    flex: 1;
    min-width: 0;
    padding: 0;
    border: 0;
    background: transparent;
    color: inherit;
    font: inherit;
    text-align: left;
    cursor: pointer;
  }
  .agent-disclosure:focus-visible {
    outline: 2px solid var(--wr-focus-ring);
    outline-offset: 2px;
    border-radius: 6px;
  }
  .agent-icon {
    display: grid;
    place-items: center;
    position: relative;
    flex: none;
    width: 30px;
    height: 28px;
  }
  .agent-icon .status-dot {
    position: absolute;
    inset: auto 0 0 auto;
    margin: 0;
    box-shadow: 0 0 0 2px var(--wr-surface);
  }
  .agent-copy {
    flex: 1;
  }
  .agent-title {
    display: inline-flex;
    align-items: center;
    gap: 4px;
  }
  .disclosure-chevron {
    flex: none;
    color: var(--wr-text-muted);
    opacity: 0.7;
    transition: transform 140ms ease;
  }
  .disclosure-chevron[data-open] {
    transform: rotate(90deg);
  }
  .agent-details-wrap {
    padding: 0 0 12px;
  }
  .agent-details {
    display: grid;
    gap: 7px;
    padding: 10px 12px;
    border-radius: 10px;
    background: var(--hub-recessed);
    box-shadow: var(--hub-recessed-shadow);
    font-size: 11.5px;
  }
  @media (prefers-color-scheme: dark) {
    .codex-icon {
      filter: brightness(0) invert(1);
    }
    .opencode-icon {
      filter: invert(1);
    }
  }
  .detail-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    min-width: 0;
  }
  .detail-key {
    color: var(--wr-text-muted);
    flex: none;
  }
  .detail-val {
    display: inline-flex;
    align-items: center;
    justify-content: flex-end;
    gap: 6px;
    min-width: 0;
    color: var(--wr-text);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .detail-id {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .mono {
    font-family: var(--hub-mono);
    font-size: 11px;
  }
  .copy-inline {
    display: inline-grid;
    place-items: center;
    flex: none;
    width: 22px;
    height: 22px;
    padding: 0;
    border: 0;
    border-radius: 5px;
    background: transparent;
    color: var(--wr-text-muted);
    cursor: pointer;
  }
  .copy-inline:hover {
    background: var(--hub-micro-fill);
    color: var(--wr-text);
  }
  .detail-footer {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    margin-top: 1px;
    padding-top: 7px;
    border-top: 1px solid var(--hub-hairline);
  }
  .detail-meta {
    color: var(--wr-text-muted);
    font-size: 10.5px;
  }
  .detail-plugin-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding-top: 7px;
    border-top: 1px solid var(--hub-hairline);
  }
  .detail-plugin-label {
    display: inline-flex;
    align-items: baseline;
    gap: 6px;
    min-width: 0;
  }
  .detail-actions {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    flex: none;
  }
  .detail-actions :global(.plugin-uninstall-btn) {
    color: var(--wr-danger);
  }
  .detail-actions :global(.plugin-uninstall-btn:hover:not(:disabled)) {
    background: var(--wr-danger-bg);
    color: var(--wr-danger);
  }
  :global(.menu-separator) {
    height: 1px;
    margin: 4px 6px;
    background: var(--hub-hairline);
  }
  h3 {
    margin: 0;
    font: inherit;
    font-weight: 650;
  }
</style>
