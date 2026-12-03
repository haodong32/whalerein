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
    onBridgeAction
  }: {
    agent: Agent;
    pending?: boolean;
    busy?: boolean;
    error?: string;
    onToggle: (agent: Agent, enabled: boolean) => void;
    onBridgeAction: (agent: Agent) => void;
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

  const bridgePresentation = {
    missing: { status: 'Bridge required', action: 'Install bridge' },
    update: { status: 'Bridge update available', action: 'Update bridge' },
    restart: { status: 'Restart DSH to load the bundled bridge', action: null },
    unhealthy: {
      status: 'Bridge is not responding or its files are damaged',
      action: 'Reinstall bridge'
    },
    conflict: { status: 'Two instances use this profile. Close one to continue.', action: null },
    ready: { status: 'Bridge healthy', action: null }
  };
  const bridgeState = $derived(agent.bridge ? bridgePresentation[agent.bridge.state] : null);

  const tone = $derived(agentStatusTone(agent.status));
  const statusLabel = $derived(agentStatusLabel(agent.status));
  const disabled = $derived(
    pending ||
      busy ||
      (agent.bridge
        ? !agent.remoteEnabled && agent.bridge.state !== 'ready'
        : !canToggleAgent(agent))
  );
  const key = $derived(agent.id.replace(/[^A-Za-z0-9_-]/g, '-'));
  const helpId = $derived(`agent-help-${key}`);
  const detailId = $derived(`agent-detail-${key}`);
  const help = $derived(
    agent.status === 'notConnected' && !pending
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
        {#if bridgeState && agent.bridge}
          <div class="agent-meta" aria-live="polite">
            <span>{bridgeState.status}</span>
            {#if agent.bridge.detail}<span>{agent.bridge.detail}</span>{/if}
            {#if bridgeState.action}
              <Button
                size="sm"
                variant="secondary"
                disabled={busy}
                onclick={() => onBridgeAction(agent)}
              >
                {bridgeState.action}
              </Button>
            {/if}
          </div>
          <details>
            <summary>Bridge versions</summary>
            <dl class="identity-details">
              <dt>Bundled</dt>
              <dd>{agent.bridge.bundledVersion}</dd>
              <dt>Installed</dt>
              <dd>{agent.bridge.installedVersion ?? 'Unavailable'}</dd>
              <dt>Running</dt>
              <dd>{agent.bridge.runningVersion ?? 'Unavailable'}</dd>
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
      <Switch
        checked={agent.remoteEnabled}
        {disabled}
        onCheckedChange={(enabled) => onToggle(agent, enabled)}
        aria-label={`Remote control for ${agent.label}`}
        aria-describedby={describedBy}
      />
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
