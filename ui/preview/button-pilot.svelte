<script lang="ts">
  import { ExternalLink, Plus } from '@lucide/svelte';
  import type { ComponentProps } from 'svelte';
  import { Button } from '../src';

  type Props = ComponentProps<typeof Button>;
  const params = new URLSearchParams(location.search);
  const theme = params.get('theme') === 'dark' ? 'dark' : 'light';
  const variant = (params.get('variant') ?? 'primary') as Props['variant'];
  const size = (params.get('size') ?? 'default') as Props['size'];
  const label = params.get('label') ?? 'Save changes';
  const loadingLabel = params.get('loadingLabel') ?? undefined;
  const width = Number(params.get('width')) || 154;
  const sceneHeight = Number(params.get('sceneHeight')) || 56;
  const state = params.get('state');
  const icon = params.get('icon');
  const loading = state === 'loading';
  const canvas = params.get('canvas') ?? '';
  const stage = params.has('stageX') && params.has('stageY');
  const background = stage
    ? `url('/__button-pilot-stage.png') no-repeat ${Number(params.get('stageX'))}px ${Number(params.get('stageY'))}px`
    : /^#[\da-f]{6}$/i.test(canvas)
      ? canvas
      : 'var(--wr-canvas)';

  document.documentElement.dataset.theme = theme;
</script>

<div
  data-testid="button-pilot"
  class="scene"
  style:width="{width + 24}px"
  style:height="{sceneHeight}px"
  style:background
>
  <div class="slot">
    <Button
      {variant}
      {size}
      disabled={state === 'disabled'}
      {loading}
      {loadingLabel}
      aria-label={icon === 'only' ? label : undefined}
    >
      {#if icon === 'leading' || icon === 'only'}<Plus size={16} />{/if}
      {#if icon !== 'only'}{label}{/if}
      {#if icon === 'trailing'}<ExternalLink size={16} />{/if}
    </Button>
  </div>
</div>

<style>
  .scene {
    box-sizing: border-box;
    padding: 10px 12px;
    font: 14px/1.5 var(--wr-font);
  }
  .slot {
    display: grid;
    align-items: start;
  }
</style>
