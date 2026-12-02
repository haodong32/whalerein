<script lang="ts">
  import { Badge, Switch } from '@whalerein/ui';
  import type { Source } from '../lib/bridge';
  import { canToggleSource, plainDetail, sourceStatusLabel, sourceStatusTone } from '../lib/format';

  let {
    source,
    pending = false,
    busy = false,
    error = '',
    onToggle
  }: {
    source: Source;
    pending?: boolean;
    busy?: boolean;
    error?: string;
    onToggle: (source: Source, enabled: boolean) => void;
  } = $props();

  const tone = $derived(sourceStatusTone(source.status));
  const statusLabel = $derived(sourceStatusLabel(source.status));
  const disabled = $derived(pending || busy || !canToggleSource(source));
  const key = $derived(source.id.replace(/[^A-Za-z0-9_-]/g, '-'));
  const helpId = $derived(`agent-help-${key}`);
  const detailId = $derived(`agent-detail-${key}`);
  const help = $derived(
    source.status === 'needsSetup' && !pending
      ? 'Turning this on sets up remote control for this agent.'
      : ''
  );
  const detail = $derived.by(() => {
    if (error) return error;
    if (source.status === 'notRunning' && source.remoteEnabled)
      return 'Remote control is on, but this agent is not running.';
    if (
      source.status === 'needsRestart' ||
      source.status === 'notRunning' ||
      source.status === 'unsupported' ||
      source.status === 'error'
    )
      return plainDetail(source.detail);
    return '';
  });
  const describedBy = $derived(
    [help ? helpId : '', detail ? detailId : ''].filter(Boolean).join(' ') || undefined
  );
</script>

<li class="agent" aria-busy={pending || undefined}>
  <div class="agent-main">
    <div class="agent-copy">
      <h3 class="agent-label">{source.label}</h3>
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
        checked={source.remoteEnabled}
        {disabled}
        onCheckedChange={(enabled) => onToggle(source, enabled)}
        aria-label={`Remote control for ${source.label}`}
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
      data-tone={error ? 'error' : source.status}
      role={error ? 'alert' : undefined}
    >
      {detail}
    </p>
  {/if}
</li>
