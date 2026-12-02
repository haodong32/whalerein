<script lang="ts">
  import { Badge, Button, Switch } from '@whalerein/ui';
  import type { Source } from '../lib/bridge';
  import { installLabel, isCodexSource, isDshSource, prettyCapability } from '../lib/format';

  let {
    source,
    index,
    attaching,
    installing,
    onToggle,
    onAttach,
    onInstall
  }: {
    source: Source;
    index: number;
    attaching: boolean;
    installing: boolean;
    onToggle: (source: Source, checked: boolean) => void;
    onAttach: (source: Source) => void;
    onInstall: (source: Source) => void;
  } = $props();

  const install = $derived(installLabel(source.install));
  const supported = $derived(
    source.install === 'installed' || source.install === 'installedWithoutPlugin'
  );
  const canAttach = $derived(supported && source.live && !source.attached);
  const codex = $derived(isCodexSource(source));
  const dsh = $derived(isDshSource(source));
  const canInstall = $derived(dsh && Boolean(source.profile) && source.install !== 'installed');
  const titleId = $derived(`source-title-${index}`);
  const helpId = $derived(`source-help-${index}`);

  const help = $derived.by(() => {
    if (source.attached) return 'This agent is attached to the Hub.';
    if (codex && source.install !== 'installed')
      return 'Codex is not available or installed. Install Codex, then add or refresh sources.';
    if (source.install === 'installedWithoutPlugin' && !source.live)
      return 'This DSH Web server is running without the WhaleRein plugin. Install it, then restart this DSH profile.';
    if (!supported) return 'This source is not supported by this Hub release.';
    if (dsh && source.install === 'installed' && !source.live)
      return 'Plugin installed. Restart this DSH profile, then add or refresh sources.';
    if (!source.live) return 'Attach is available when this source is online.';
    if (source.install === 'installedWithoutPlugin')
      return 'Attaching prepares this profile with the WhaleRein plugin.';
    return '';
  });
</script>

<li class="source" aria-labelledby={titleId}>
  <div class="source-head">
    <div class="source-title">
      <h3 id={titleId}>{source.label}</h3>
      <p class="source-product">{source.product}</p>
    </div>
    <div class="source-badges">
      <Badge tone={source.live ? 'success' : 'neutral'}>{source.live ? 'Live' : 'Offline'}</Badge>
      {#if source.attached}<Badge tone="success">Attached</Badge>{/if}
      <Badge tone={install.tone}>{install.label}</Badge>
    </div>
  </div>

  <div class="source-controls">
    <div class="share-control">
      <Switch
        checked={source.checked}
        disabled={!supported}
        onCheckedChange={(checked) => onToggle(source, checked)}
        aria-label={`Share ${source.label}`}
      />
      <span class="share-label">{source.checked ? 'Shared' : 'Not shared'}</span>
    </div>
    <div class="attach-control">
      {#if canInstall}
        <Button
          variant="primary"
          size="sm"
          loading={installing}
          loadingLabel="Installing…"
          disabled={installing}
          aria-label={`Install plugin for ${source.label}`}
          aria-describedby={help ? helpId : undefined}
          onclick={() => onInstall(source)}
        >
          Install plugin
        </Button>
      {:else if source.attached}
        <Button
          variant="secondary"
          size="sm"
          disabled
          aria-label={`${source.label} is attached`}
        >
          Attached
        </Button>
      {:else}
        <Button
          variant="secondary"
          size="sm"
          loading={attaching}
          loadingLabel="Attaching…"
          disabled={!canAttach || attaching}
          aria-label={`Attach ${source.label}`}
          title="Verify this running agent and register it with the Hub"
          aria-describedby={help ? helpId : undefined}
          onclick={() => onAttach(source)}
        >
          Attach
        </Button>
      {/if}
    </div>
  </div>

  {#if help}
    <p class="source-help" id={helpId}>{help}</p>
  {/if}

  {#if source.capabilities.length}
    <ul class="capabilities" aria-label={`Capabilities for ${source.label}`}>
      {#each source.capabilities as capability (capability)}
        <li><Badge tone="neutral">{prettyCapability(capability)}</Badge></li>
      {/each}
    </ul>
  {/if}
</li>
