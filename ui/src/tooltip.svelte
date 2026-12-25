<script lang="ts">
  import BubbleSurface from './bubble-surface.svelte';
  import { Tooltip } from 'bits-ui';
  import type { Snippet } from 'svelte';
  let { text, children }: { text: string; children: Snippet } = $props();
</script>

<Tooltip.Provider>
  <Tooltip.Root>
    <Tooltip.Trigger class="wr-icon-button">{@render children()}</Tooltip.Trigger><Tooltip.Portal>
      <Tooltip.Content class="wr-tooltip" role="tooltip" sideOffset={8} collisionPadding={12}>
        <BubbleSurface>{text}</BubbleSurface>
      </Tooltip.Content>
    </Tooltip.Portal>
  </Tooltip.Root>
</Tooltip.Provider>
