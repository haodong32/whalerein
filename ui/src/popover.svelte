<script lang="ts">
  import BubbleSurface from './bubble-surface.svelte';
  import { Popover } from 'bits-ui';
  import type { Snippet } from 'svelte';
  let {
    label,
    children,
    side = 'bottom'
  }: { label: string; children: Snippet; side?: 'top' | 'bottom' | 'left' | 'right' } = $props();
</script>

<Popover.Root>
  <Popover.Trigger class="wr-button wr-button--secondary">{label}</Popover.Trigger><Popover.Portal>
    <Popover.Content
      class="wr-popover"
      {side}
      sideOffset={8}
      collisionPadding={12}
      aria-label={label}
    >
      <BubbleSurface>{@render children()}</BubbleSurface>
    </Popover.Content>
  </Popover.Portal>
</Popover.Root>
