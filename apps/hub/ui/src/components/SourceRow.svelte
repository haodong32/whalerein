<script lang="ts">
  import { Badge, Button, Switch, toast } from '@whalerein/ui';
  import {
    agentStatusLabel,
    agentStatusTone,
    canToggleAgent,
    formatErrorTime,
    plainDetail
  } from '../lib/format';
  import type { Agent } from '../lib/format';
  import { bridge, safeDetail, type AgentIncarnation } from '../lib/bridge';

  let {
    agent,
    pending = false,
    busy = false,
    error = '',
    onToggle,
    onAppServerAction,
    onConnectCodex
  }: {
    agent: Agent;
    pending?: boolean;
    busy?: boolean;
    error?: string;
    onToggle: (agent: Agent, enabled: boolean) => void;
    onAppServerAction: (agent: Agent) => void;
    onConnectCodex: (agent: Agent) => void;
  } = $props();

  let incarnation = $state<AgentIncarnation | null>(null);
  let incarnationError = $state('');
  let loadingDetails = $state(false);

  async function showDetails(event: Event) {
    if (!(event.currentTarget as HTMLDetailsElement).open || !agent.agentId) return;
    loadingDetails = true;
    incarnationError = '';
    try {
      incarnation = await bridge.ownerAgentIncarnation(agent.agentId);
    } catch (error) {
      incarnationError = safeDetail(error);
    } finally {
      loadingDetails = false;
    }
  }

  async function copy(value: string, label: string) {
    try {
      await navigator.clipboard.writeText(value);
      toast.success(`${label} copied`);
    } catch {
      toast.error(`Could not copy ${label.toLowerCase()}`);
    }
  }

  const appServerPresentation = {
    missing: {
      badge: 'Plugin required',
      tone: 'warning',
      status: 'DSH App Server required',
      action: 'Install DSH App Server'
    },
    update: {
      badge: 'Update required',
      tone: 'warning',
      status: 'DSH App Server update required',
      action: 'Update DSH App Server'
    },
    restart: {
      badge: 'Not running',
      tone: 'neutral',
      status: 'Restart this DSH profile to load the App Server',
      action: null
    },
    unhealthy: {
      badge: 'Needs attention',
      tone: 'danger',
      status: 'DSH App Server is unavailable',
      action: 'Repair DSH App Server'
    },
    conflict: {
      badge: 'Conflict',
      tone: 'danger',
      status: 'Two DSH processes use this profile. Close one to continue.',
      action: null
    },
    ready: { badge: 'Ready', tone: 'success', status: null, action: null }
  } as const;
  const appServerState = $derived(
    agent.appServer?.state === 'conflict' && agent.appServer.repairable
      ? {
          ...appServerPresentation.conflict,
          status: 'Conflicting plugins in this DSH profile',
          action: 'Repair DSH App Server'
        }
      : agent.appServer
        ? appServerPresentation[agent.appServer.state]
        : null
  );

  const tone = $derived(appServerState?.tone ?? agentStatusTone(agent.status));
  const statusLabel = $derived(
    agent.appServer?.runningVersion
      ? 'Running'
      : (appServerState?.badge ?? agentStatusLabel(agent.status))
  );
  const disabled = $derived(pending || busy || !canToggleAgent(agent));
  const key = $derived(agent.id.replace(/[^A-Za-z0-9_-]/g, '-'));
  const helpId = $derived(`agent-help-${key}`);
  const detailId = $derived(`agent-detail-${key}`);
  const help = $derived(
    agent.readOnly
      ? 'Share Codex history and live output with paired devices.'
      : agent.status === 'notConnected' && !pending
        ? 'Turning this on sets up remote control for this agent.'
        : ''
  );
  const detail = $derived.by(() => {
    if (error) return error;
    if (
      agent.status === 'conflict' ||
      agent.status === 'identityUnstable' ||
      agent.status === 'notRunning' ||
      agent.status === 'notAvailable' ||
      agent.status === 'reconnecting' ||
      agent.status === 'error' ||
      agent.status === 'notConnected'
    )
      return plainDetail(agent.detail);
    return '';
  });
  const describedBy = $derived(
    [help ? helpId : '', detail ? detailId : ''].filter(Boolean).join(' ') || undefined
  );
</script>

<li class="agent" data-agent-id={agent.id} aria-busy={pending || undefined}>
  <div class="agent-main">
    <div class="agent-copy">
      <h3 class="agent-label">{agent.label}</h3>
      <div class="agent-meta">
        <Badge {tone}>
          <span class="agent-status">{statusLabel}</span>
        </Badge>
        {#if agent.profile}<span>Profile {agent.profile}</span>{/if}
        {#if appServerState && agent.appServer}
          <div class="agent-meta" aria-live="polite">
            {#if appServerState.status}<span>{appServerState.status}</span>{/if}
            {#if agent.appServer.detail}<span>{agent.appServer.detail}</span>{/if}
            {#if appServerState.action}
              <Button
                size="sm"
                variant="secondary"
                disabled={busy}
                onclick={() => onAppServerAction(agent)}
              >
                {appServerState.action}
              </Button>
            {/if}
          </div>
          <details>
            <summary>DSH App Server versions</summary>
            <dl class="identity-details">
              <dt>Bundled</dt>
              <dd>{agent.appServer.bundledVersion}</dd>
              <dt>Installed</dt>
              <dd>{agent.appServer.installedVersion ?? 'Unavailable'}</dd>
              <dt>Running</dt>
              <dd>{agent.appServer.runningVersion ?? 'Unavailable'}</dd>
            </dl>
          </details>
        {/if}

        {#if agent.agentId}<span>{agent.clients} clients</span>{/if}
        {#if pending}
          <span class="agent-pending" aria-live="polite">Working…</span>
        {/if}
      </div>
    </div>
    <div class="agent-control">
      {#if agent.readOnly && (!agent.remoteEnabled || agent.status !== 'ready')}
        <Button variant="secondary" size="sm" disabled={busy} onclick={() => onConnectCodex(agent)}>
          Connect Codex
        </Button>
      {/if}
      {#if !agent.readOnly || agent.remoteEnabled}
        <Switch
          checked={agent.remoteEnabled}
          {disabled}
          onCheckedChange={(enabled) => onToggle(agent, enabled)}
          aria-label={agent.readOnly
            ? `Share sessions for ${agent.label}`
            : `Remote control for ${agent.label}`}
          aria-describedby={describedBy}
        />
      {/if}
    </div>
  </div>

  {#if agent.agentId}
    <details ontoggle={showDetails}>
      <summary aria-label={`Agent details for ${agent.label}`}>Agent details</summary>
      <dl class="identity-details">
        <dt>Agent ID</dt>
        <dd>
          <code>{agent.agentId}</code>
          <Button variant="ghost" size="sm" onclick={() => copy(agent.agentId!, 'Agent ID')}>
            Copy Agent ID
          </Button>
        </dd>
        {#if loadingDetails}
          <dt>Current incarnation</dt>
          <dd aria-live="polite">Loading…</dd>
        {:else if incarnationError}
          <dt>Current incarnation</dt>
          <dd role="alert">{incarnationError}</dd>
        {:else if incarnation}
          <dt>Current incarnation</dt>
          <dd>
            <code>{incarnation.currentInstanceId}</code>
            <Button
              variant="ghost"
              size="sm"
              onclick={() => copy(incarnation!.currentInstanceId, 'Incarnation ID')}
            >
              Copy incarnation ID
            </Button>
          </dd>
          <dt>Endpoint</dt>
          <dd>{incarnation.endpoint || 'Unavailable'}</dd>
          <dt>Started</dt>
          <dd>{formatErrorTime(incarnation.startedAtUnixMs ?? 0)}</dd>
        {:else}
          <dt>Current incarnation</dt>
          <dd>No running process</dd>
        {/if}
      </dl>
    </details>
  {/if}

  {#if help}
    <p class="agent-help" id={helpId}>{help}</p>
  {/if}

  {#if detail}
    <p
      class="agent-detail"
      id={detailId}
      data-tone={error ? 'error' : agent.status}
      role={error ? 'alert' : undefined}
    >
      {detail}
    </p>
  {/if}
</li>

<style>
  details {
    margin-block-start: 0.5rem;
  }
  summary {
    cursor: pointer;
  }
  .identity-details {
    margin-block-end: 0;
  }
  dt {
    font-weight: 600;
  }
  dd {
    margin: 0 0 0.5rem;
    overflow-wrap: anywhere;
  }
</style>
