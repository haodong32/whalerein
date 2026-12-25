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
    busy = false,
    onOpenChange,
    onEscapeKeydown,
    onInteractOutside
  }: {
    open?: boolean;
    title: string;
    description?: string;
    closeLabel: string;
    children?: Snippet;
    actions?: Snippet;
    busy?: boolean;
    onOpenChange?: (open: boolean) => void;
    onEscapeKeydown?: (event: KeyboardEvent) => void;
    onInteractOutside?: (event: PointerEvent) => void;
  } = $props();

  function guardCloseClick(event: MouseEvent) {
    if (busy) event.preventDefault();
  }

  // Block only activation keys; preventing Tab would trap keyboard focus on
  // the disabled close control instead of letting it reach the consumer's
  // actions.
  function guardCloseKeydown(event: KeyboardEvent) {
    if (busy && (event.key === 'Enter' || event.key === ' ')) event.preventDefault();
  }
</script>

<Dialog.Root bind:open {onOpenChange}>
  <Dialog.Portal>
    <Dialog.Overlay class="wr-overlay" /><Dialog.Content
      class="wr-floating wr-dialog"
      aria-busy={busy || undefined}
      onEscapeKeydown={(event) => {
        onEscapeKeydown?.(event);
        if (busy) event.preventDefault();
      }}
      onInteractOutside={(event) => {
        onInteractOutside?.(event);
        if (busy) event.preventDefault();
      }}
    >
      <div>
        <Dialog.Title class="wr-dialog-title">
          {title}
        </Dialog.Title>{#if description}<Dialog.Description class="wr-dialog-description">
            {description}
          </Dialog.Description>{/if}
      </div>
      <Dialog.Close
        class="wr-icon-button wr-dialog-close"
        type="button"
        aria-label={closeLabel}
        aria-disabled={busy || undefined}
        onclick={guardCloseClick}
        onkeydown={guardCloseKeydown}
      >
        <X size={16} />
      </Dialog.Close>
      {#if children}<div>{@render children()}</div>{/if}{#if actions}<div class="wr-dialog-actions">
          {@render actions()}
        </div>{/if}
    </Dialog.Content>
  </Dialog.Portal>
</Dialog.Root>
