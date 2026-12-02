<script lang="ts">
  import { Badge, Button, Switch } from '@whalerein/ui';
  import type { Source } from '../lib/bridge';
  import { installLabel, isCodexSource, prettyCapability } from '../lib/format';

  let {
    source,
    index,
    attaching,
    onToggle,
    onAttach
  }: {
    source: Source;
    index: number;
    attaching: boolean;
    onToggle: (source: Source, checked: boolean) => void;
    onAttach: (source: Source) => void;
  } = $props();

  const install = $derived(installLabel(source.install));
  const supported = $derived(
    source.install === 'installed' || source.install === 'installedWithoutPlugin'
  );
  const canAttach = $derived(supported && source.live);
  const codex = $derived(isCodexSource(source));
  const titleId = $derived(`source-title-${index}`);
  const helpId = $derived(`source-help-${index}`);

  const help = $derived.by(() => {
    if (codex && source.install !== 'installed')
      return 'Codex is not available or installed. Install Codex, then add or refresh sources.';
    if (source.install === 'installedWithoutPlugin' && !source.live)
      return 'This DSH Web server is running without the WhaleRein plugin. Restart it with the plugin, then add or refresh sources.';
    if (!supported) return 'This source is not supported by this Hub release.';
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
      <Button
        variant="secondary"
        size="sm"
        loading={attaching}
        loadingLabel="Attaching…"
        disabled={!canAttach || attaching}
        aria-label={`Attach ${source.label}`}
        aria-describedby={help ? helpId : undefined}
        onclick={() => onAttach(source)}
      >
        Attach
      </Button>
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
