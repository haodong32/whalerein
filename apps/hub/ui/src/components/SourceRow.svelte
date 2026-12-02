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
  const helpId = $derived(`agent-help-${source.id.replace(/[^A-Za-z0-9_-]/g, '-')}`);
  const help = $derived.by(() => {
    if (source.status === 'needsRestart') return 'Restart DSH to finish setup';
    if (source.status === 'needsSetup' && !pending)
      return 'Turning this on sets up remote control for this agent.';
    return '';
  });
  const detail = $derived(error || (source.status === 'error' ? plainDetail(source.detail) : ''));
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
        aria-describedby={help ? helpId : undefined}
      />
    </div>
  </div>

  {#if help}
    <p class="agent-help" id={helpId}>{help}</p>
  {/if}

  {#if detail}
    <p class="agent-detail" role={error ? 'alert' : undefined}>{detail}</p>
  {/if}
</li>
