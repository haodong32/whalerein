<script lang="ts">
  import { Dialog } from 'bits-ui';
  import { X } from '@lucide/svelte';
  import type { Snippet } from 'svelte';
  let {
    open = $bindable(false),
    title,
    description,
    closeLabel,
    children,
    actions,
    onOpenChange
  }: {
    open?: boolean;
    title: string;
    description?: string;
    closeLabel: string;
    children?: Snippet;
    actions?: Snippet;
    onOpenChange?: (open: boolean) => void;
  } = $props();
</script>

<Dialog.Root bind:open {onOpenChange}>
  <Dialog.Portal>
    <Dialog.Overlay class="wr-overlay" /><Dialog.Content class="wr-floating wr-dialog">
      <div>
        <Dialog.Title class="wr-dialog-title">
          {title}
        </Dialog.Title>{#if description}<Dialog.Description class="wr-dialog-description">
            {description}
          </Dialog.Description>{/if}
      </div>
      <Dialog.Close class="wr-icon-button wr-dialog-close" aria-label={closeLabel}>
        <X size={16} />
      </Dialog.Close>
      {#if children}<div>{@render children()}</div>{/if}{#if actions}<div class="wr-dialog-actions">
          {@render actions()}
        </div>{/if}
    </Dialog.Content>
  </Dialog.Portal>
</Dialog.Root>
