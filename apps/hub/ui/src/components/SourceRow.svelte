<script lang="ts">
  import { Badge, Switch } from '@whalerein/ui';
  import { agentStatusLabel, agentStatusTone, canToggleAgent, plainDetail } from '../lib/format';
  import type { Agent } from '../lib/format';

  let {
    agent,
    pending = false,
    busy = false,
    error = '',
    onToggle
  }: {
    agent: Agent;
    pending?: boolean;
    busy?: boolean;
    error?: string;
    onToggle: (agent: Agent, enabled: boolean) => void;
  } = $props();

  const tone = $derived(agentStatusTone(agent.status));
  const statusLabel = $derived(agentStatusLabel(agent.status));
  const disabled = $derived(pending || busy || !canToggleAgent(agent));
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
